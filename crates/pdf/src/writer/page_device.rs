//! Translates [`rupdf_display::Event`] streams into compact PDF content streams and resources.

use std::collections::HashMap;
use std::io::Write as _;
use std::sync::Arc;

use rupdf_codec::image::{AlphaMode, DecodeOptions, decode_image};
use rupdf_color::{ColorParams, ColorSpace, ColorSpaceKind, Converter, Overprint, RenderingIntent};
use rupdf_core::number::format_real_f32;
use rupdf_core::{Matrix, Path, PathSegment, Point, Rect};
use rupdf_display::{
    BlendMode, ColorFunction, Device, DeviceError, DisplayList, Event, FillRule, GlyphDrawing,
    Group, Image, LineCap, LineJoin, Mask, MaskKind, MetatextKind, Paint, ReplayOptions, Shading,
    ShadingKind, StrokeStyle, StructureRole, Text, TextFont, TextSpan, Tile,
};
use rupdf_font::{
    BitmapPixels, ColorGlyph, CompositeMode, GlyphColor, GlyphId, GradientExtend, GradientStop,
    PaintBrush, PaintNode, WritingMode,
};

use super::error::WritePdfError;
use super::fonts::FontStore;
use super::objects::{
    Target, f32_array, matrix_array, pack, print_dict, print_name, print_string, real32, rect_array,
};
use super::resources::{ColorSpaceRef, ExtGStateSpec, ResourceStore};
use super::stroke::{expand_stroke, needs_expansion};
use super::structure::{StructureAttributes, StructureBuilder};
use crate::syntax::{Dict, Name, ObjRef, Object, PdfString};

/// Resource dictionary entries collected for a single PDF content stream (page, form, pattern,
/// or Type 3 glyph), preserving deterministic insertion order.
#[derive(Debug, Default)]
pub(super) struct LocalResources {
    fonts: ResourceMap,
    xobjects: ResourceMap,
    ext_gstates: ResourceMap,
    color_spaces: ResourceMap,
    shadings: ResourceMap,
    patterns: ResourceMap,
    properties: ResourceMap,
    default_gray: Option<Object>,
    default_rgb: Option<Object>,
    default_cmyk: Option<Object>,
}

#[derive(Debug, Default)]
struct ResourceMap {
    order: Vec<(String, ObjRef)>,
    by_ref: HashMap<ObjRef, String>,
}

impl ResourceMap {
    fn get_or_insert(&mut self, prefix: &str, id: ObjRef) -> String {
        if let Some(name) = self.by_ref.get(&id) {
            return name.clone();
        }
        let name = format!("{prefix}{}", self.order.len());
        self.order.push((name.clone(), id));
        self.by_ref.insert(id, name.clone());
        name
    }

    fn to_dict(&self) -> Option<Dict> {
        if self.order.is_empty() {
            return None;
        }
        let mut dict = Dict::new();
        for (name, id) in &self.order {
            dict.set(name, *id);
        }
        Some(dict)
    }
}

impl LocalResources {
    pub(super) fn font(&mut self, id: ObjRef) -> String {
        self.fonts.get_or_insert("F", id)
    }

    pub(super) fn xobject(&mut self, id: ObjRef) -> String {
        self.xobjects.get_or_insert("X", id)
    }

    pub(super) fn ext_gstate(&mut self, id: ObjRef) -> String {
        self.ext_gstates.get_or_insert("GS", id)
    }

    pub(super) fn color_space(&mut self, id: ObjRef) -> String {
        self.color_spaces.get_or_insert("CS", id)
    }

    pub(super) fn shading(&mut self, id: ObjRef) -> String {
        self.shadings.get_or_insert("Sh", id)
    }

    pub(super) fn pattern(&mut self, id: ObjRef) -> String {
        self.patterns.get_or_insert("P", id)
    }

    pub(super) fn property(&mut self, id: ObjRef) -> String {
        self.properties.get_or_insert("MC", id)
    }

    pub(super) fn to_dict(&self) -> Dict {
        let mut dict = Dict::new();
        if let Some(d) = self.fonts.to_dict() {
            dict.set("Font", d);
        }
        if let Some(d) = self.xobjects.to_dict() {
            dict.set("XObject", d);
        }
        if let Some(d) = self.ext_gstates.to_dict() {
            dict.set("ExtGState", d);
        }
        let mut cs = self.color_spaces.to_dict().unwrap_or_default();
        if let Some(obj) = &self.default_gray {
            cs.set("DefaultGray", obj.clone());
        }
        if let Some(obj) = &self.default_rgb {
            cs.set("DefaultRGB", obj.clone());
        }
        if let Some(obj) = &self.default_cmyk {
            cs.set("DefaultCMYK", obj.clone());
        }
        if !cs.is_empty() {
            dict.set("ColorSpace", cs);
        }
        if let Some(d) = self.shadings.to_dict() {
            dict.set("Shading", d);
        }
        if let Some(d) = self.patterns.to_dict() {
            dict.set("Pattern", d);
        }
        if let Some(d) = self.properties.to_dict() {
            dict.set("Properties", d);
        }
        dict
    }
}

/// Graphics state tracked per `q`/`Q` level to avoid emitting redundant PDF operators.
#[derive(Debug, Clone)]
struct TrackedState {
    fill_cs: Option<ColorSpaceRef>,
    fill_color: Vec<f32>,
    stroke_cs: Option<ColorSpaceRef>,
    stroke_color: Vec<f32>,
    line_width: f32,
    line_cap: LineCap,
    line_join: LineJoin,
    miter_limit: f32,
    dashes: Vec<f32>,
    dash_phase: f32,
    intent: RenderingIntent,
    fill_alpha: u32,
    stroke_alpha: u32,
    blend_mode: BlendMode,
    overprint_fill: bool,
    overprint_stroke: bool,
    overprint_mode: u8,
    text_mode: u8,
}

impl Default for TrackedState {
    fn default() -> Self {
        Self {
            fill_cs: Some(ColorSpaceRef::Device("DeviceGray")),
            fill_color: vec![0.0],
            stroke_cs: Some(ColorSpaceRef::Device("DeviceGray")),
            stroke_color: vec![0.0],
            line_width: 1.0,
            line_cap: LineCap::Butt,
            line_join: LineJoin::Miter,
            miter_limit: 10.0,
            dashes: Vec::new(),
            dash_phase: 0.0,
            intent: RenderingIntent::RelativeColorimetric,
            fill_alpha: 1.0_f32.to_bits(),
            stroke_alpha: 1.0_f32.to_bits(),
            blend_mode: BlendMode::Normal,
            overprint_fill: false,
            overprint_stroke: false,
            overprint_mode: 0,
            text_mode: 0,
        }
    }
}

enum FrameKind {
    Page,
    Group(Arc<Group>),
    Mask(Arc<Mask>),
    Tile(Arc<Tile>),
    Type3,
}

struct StreamFrame {
    kind: FrameKind,
    form_ref: Option<ObjRef>,
    struct_key: Option<i64>,
    next_mcid: i64,
    had_inner_marks: bool,
    content: Vec<u8>,
    resources: LocalResources,
    /// Maps page space (or glyph em-space for Type 3) into this stream's coordinate system.
    to_stream: Matrix,
    states: Vec<TrackedState>,
    /// Tracks active `q` pushes corresponding to `Clip*` / `EndMask` so `PopClip` balances.
    clip_depth: usize,
    /// Whether a structure MCID `BDC` is open on this stream.
    open_mcid: Option<usize>,
    /// Number of open inline metatext `BDC` blocks.
    metatext_depth: usize,
    /// Number of open artifact `BMC` blocks.
    artifact_depth: usize,
}

impl StreamFrame {
    fn new(kind: FrameKind, to_stream: Matrix) -> Self {
        Self {
            kind,
            form_ref: None,
            struct_key: None,
            next_mcid: 0,
            had_inner_marks: false,
            content: Vec::new(),
            resources: LocalResources::default(),
            to_stream,
            states: vec![TrackedState::default()],
            clip_depth: 0,
            open_mcid: None,
            metatext_depth: 0,
            artifact_depth: 0,
        }
    }

    fn new_group(group: Arc<Group>, to_stream: Matrix, form_ref: ObjRef) -> Self {
        Self {
            form_ref: Some(form_ref),
            ..Self::new(FrameKind::Group(group), to_stream)
        }
    }

    fn state(&self) -> &TrackedState {
        self.states
            .last()
            .expect("state stack always has a base frame")
    }

    fn state_mut(&mut self) -> &mut TrackedState {
        self.states
            .last_mut()
            .expect("state stack always has a base frame")
    }

    fn push_q(&mut self) {
        self.close_mcid();
        self.content.extend_from_slice(b"q\n");
        let top = self.state().clone();
        self.states.push(top);
    }

    fn pop_q(&mut self) {
        self.close_mcid();
        if self.states.len() > 1 {
            self.states.pop();
            self.content.extend_from_slice(b"Q\n");
        }
    }

    fn close_mcid(&mut self) {
        if self.open_mcid.take().is_some() {
            self.content.extend_from_slice(b"EMC\n");
        }
    }
}

/// Output produced by rendering one page through [`PageDevice`].
pub(super) struct FinishedPage {
    pub(super) content: Vec<u8>,
    pub(super) resources: Dict,
    pub(super) struct_parents: Option<i64>,
    pub(super) used_transparency: bool,
}

/// Device translating [`Event`]s into a PDF page content stream and deduplicated resources.
pub(super) struct PageDevice<'a, T: Target + ?Sized> {
    target: &'a mut T,
    resources: &'a mut ResourceStore,
    fonts: &'a mut FontStore,
    structure: &'a mut StructureBuilder,
    page_ref: ObjRef,
    page_bounds: Rect,
    frames: Vec<StreamFrame>,
    /// True while emitting inside a Type 3 glyph or muted context (no tagging).
    muted: bool,
    used_transparency: bool,
}

impl<'a, T: Target + ?Sized> PageDevice<'a, T> {
    /// Creates a device for rendering one page whose `MediaBox` is `[0, 0, width, height]`.
    pub(super) fn new(
        target: &'a mut T,
        resources: &'a mut ResourceStore,
        fonts: &'a mut FontStore,
        structure: &'a mut StructureBuilder,
        page_ref: ObjRef,
        bounds: Rect,
    ) -> Self {
        let to_pdf = Matrix::new(1.0, 0.0, 0.0, -1.0, -bounds.x0, bounds.y1);
        Self {
            target,
            resources,
            fonts,
            structure,
            page_ref,
            page_bounds: bounds,
            frames: vec![StreamFrame::new(FrameKind::Page, to_pdf)],
            muted: false,
            used_transparency: false,
        }
    }

    /// Creates a nested device for rendering a Type 3 glyph drawing (em space scaled by 1000),
    /// seeded with the Type 3 font bucket's shared [`LocalResources`] so per-glyph resources
    /// receive distinct names across all glyphs in the bucket.
    fn new_type3(
        target: &'a mut T,
        resources: &'a mut ResourceStore,
        fonts: &'a mut FontStore,
        structure: &'a mut StructureBuilder,
        page_ref: ObjRef,
        bucket_resources: LocalResources,
    ) -> Self {
        let mut root = StreamFrame::new(FrameKind::Type3, Matrix::scale(1000.0, 1000.0));
        root.resources = bucket_resources;
        Self {
            target,
            resources,
            fonts,
            structure,
            page_ref,
            page_bounds: Rect::new(0.0, 0.0, 1000.0, 1000.0),
            frames: vec![root],
            muted: true,
            used_transparency: false,
        }
    }

    fn render_type3_list(
        mut self,
        list: &DisplayList,
    ) -> Result<(Vec<u8>, LocalResources), WritePdfError> {
        let replay_opts = ReplayOptions {
            transform: Matrix::IDENTITY,
            area: None,
            cancel: self.resources.cancel().clone(),
        };
        list.replay(&mut self, &replay_opts)?;
        while self.frames.len() > 1 {
            if let Some(mut frame) = self.frames.pop() {
                match std::mem::replace(&mut frame.kind, FrameKind::Type3) {
                    FrameKind::Group(g) => self.finish_group_frame(frame, g)?,
                    FrameKind::Mask(m) => self.finish_mask_frame(frame, m)?,
                    FrameKind::Tile(t) => self.finish_tile_frame(frame, t)?,
                    FrameKind::Page | FrameKind::Type3 => {}
                }
            }
        }
        let mut root = self
            .frames
            .pop()
            .expect("Type 3 device always has a root frame");
        root.close_mcid();
        while root.states.len() > 1 {
            root.pop_q();
        }
        Ok((root.content, root.resources))
    }

    /// Replays `list` into this device and returns the finished page content and resources.
    pub(super) fn render_list(mut self, list: &DisplayList) -> Result<FinishedPage, WritePdfError> {
        let replay_opts = ReplayOptions {
            transform: Matrix::IDENTITY,
            area: None,
            cancel: self.resources.cancel().clone(),
        };
        list.replay(&mut self, &replay_opts)?;
        self.finish_page()
    }

    /// Returns whether marked-content structure tags (`BDC`/`EMC`) may be emitted in the current
    /// frame stack (allowed on the root page and inside transparency groups, muted inside soft
    /// masks, tiling patterns, and Type 3 glyph streams).
    fn can_tag(&self) -> bool {
        !self.muted
            && self
                .frames
                .iter()
                .all(|f| matches!(f.kind, FrameKind::Page | FrameKind::Group(_)))
    }

    /// Opens an explicit tagged structure element with full [`StructureAttributes`] at the current
    /// point in the content stream (used by [`PageBuilder`](super::PageBuilder)).
    pub(super) fn begin_tagged_element(
        &mut self,
        role: Option<StructureRole>,
        name: &str,
        attrs: StructureAttributes,
    ) {
        if !self.can_tag() {
            return;
        }
        self.frame_mut().close_mcid();
        self.structure
            .begin_element(role, name, Some(self.page_ref), attrs);
    }

    /// Closes the most recently opened tagged structure element.
    pub(super) fn end_tagged_element(&mut self) {
        if !self.can_tag() {
            return;
        }
        self.frame_mut().close_mcid();
        self.structure.end_element();
    }

    /// Draws text using a pre-allocated Standard 14 font inside the current tagging and graphics
    /// state.
    pub(super) fn draw_standard_text(
        &mut self,
        font_ref: ObjRef,
        size: f32,
        origin: Point,
        encoded_bytes: &[u8],
        paint: &Paint,
    ) -> Result<(), WritePdfError> {
        self.resources.conformance.has_text = true;
        self.ensure_marked_for_draw();
        self.apply_paint(paint, false)?;
        let fname = self.frame_mut().resources.font(font_ref);
        let pdf_pos = self.frame().to_stream.transform_point(origin);
        let out = &mut self.frame_mut().content;
        out.extend_from_slice(b"BT\n");
        let _ = writeln!(out, "/{fname} {} Tf", format_real_f32(size));
        emit_tm(out, Matrix::translate(pdf_pos.x, pdf_pos.y));
        print_string(out, &PdfString::new(encoded_bytes));
        out.extend_from_slice(b" Tj\nET\n");
        Ok(())
    }

    /// Draws an already-embedded Image `XObject` into `rect` (page space) inside the current
    /// tagging state.
    pub(super) fn draw_existing_image(&mut self, img_ref: ObjRef, rect: Rect) {
        let pdf_rect = self.frame().to_stream.transform_rect(rect);
        let place = Matrix::new(
            pdf_rect.width(),
            0.0,
            0.0,
            pdf_rect.height(),
            pdf_rect.x0,
            pdf_rect.y0,
        );
        self.frame_mut().push_q();
        self.ensure_marked_for_draw();
        emit_cm(&mut self.frame_mut().content, place);
        let xname = self.frame_mut().resources.xobject(img_ref);
        let _ = writeln!(self.frame_mut().content, "/{xname} Do");
        self.frame_mut().pop_q();
    }

    /// Appends raw PDF content stream operators inside the current frame.
    pub(super) fn push_raw_ops(&mut self, ops: &[u8]) {
        self.frame_mut().content.extend_from_slice(ops);
        if !ops.ends_with(b"\n") {
            self.frame_mut().content.push(b'\n');
        }
    }

    /// Finalizes all open scopes and returns the page content stream and resources.
    pub(super) fn finish_page(mut self) -> Result<FinishedPage, WritePdfError> {
        while self.frames.len() > 1 {
            let popped = self.frames.pop();
            if let Some(mut frame) = popped {
                match std::mem::replace(&mut frame.kind, FrameKind::Page) {
                    FrameKind::Group(g) => self.finish_group_frame(frame, g)?,
                    FrameKind::Mask(m) => self.finish_mask_frame(frame, m)?,
                    FrameKind::Tile(t) => self.finish_tile_frame(frame, t)?,
                    FrameKind::Page | FrameKind::Type3 => {}
                }
            }
        }
        let mut root = self
            .frames
            .pop()
            .expect("page device always has a root frame");
        root.close_mcid();
        while root.metatext_depth > 0 {
            root.content.extend_from_slice(b"EMC\n");
            root.metatext_depth -= 1;
        }
        while root.artifact_depth > 0 {
            root.content.extend_from_slice(b"EMC\n");
            root.artifact_depth -= 1;
        }
        while root.states.len() > 1 {
            root.pop_q();
        }
        Ok(FinishedPage {
            content: root.content,
            resources: root.resources.to_dict(),
            struct_parents: root.struct_key,
            used_transparency: self.used_transparency,
        })
    }

    fn frame(&self) -> &StreamFrame {
        self.frames
            .last()
            .expect("frame stack always has at least one frame")
    }

    fn frame_mut(&mut self) -> &mut StreamFrame {
        self.frames
            .last_mut()
            .expect("frame stack always has at least one frame")
    }

    /// Ensures the current drawing operation sits inside the active structure element's MCID
    /// (or marks untagged content for PDF/UA diagnostics).
    fn ensure_marked_for_draw(&mut self) {
        if !self.can_tag() {
            return;
        }
        if self.frame().artifact_depth > 0 {
            self.frame_mut().had_inner_marks = true;
            return;
        }
        let Some(elem_idx) = self.structure.current() else {
            self.resources.conformance.has_untagged_content = true;
            return;
        };
        if self.frame().open_mcid == Some(elem_idx) {
            return;
        }
        self.frame_mut().close_mcid();
        let stream_key = match self.frame().struct_key {
            Some(k) => k,
            None => {
                let k = self.structure.alloc_page_key();
                self.frame_mut().struct_key = Some(k);
                k
            }
        };
        let stm_ref = self.frame().form_ref;
        let mcid = self.frame().next_mcid;
        self.frame_mut().next_mcid += 1;
        if let Some(tag_name) =
            self.structure
                .add_mcid_in_stream(stream_key, self.page_ref, stm_ref, mcid)
        {
            let tag = Name::new(tag_name);
            let frame = self.frame_mut();
            print_name(&mut frame.content, &tag);
            let _ = writeln!(frame.content, " << /MCID {mcid} >> BDC");
            frame.open_mcid = Some(elem_idx);
            frame.had_inner_marks = true;
        }
    }

    fn handle_event(&mut self, event: &Event) -> Result<(), WritePdfError> {
        self.resources.cancel().check()?;
        match event {
            Event::FillPath {
                path,
                rule,
                transform,
                paint,
            } => self.fill_path(path, *rule, *transform, paint),
            Event::StrokePath {
                path,
                style,
                transform,
                paint,
            } => self.stroke_path(path, style, *transform, paint),
            Event::ClipPath {
                path,
                rule,
                transform,
            } => self.clip_path(path, *rule, *transform),
            Event::ClipStrokePath {
                path,
                style,
                transform,
            } => {
                let expanded = expand_stroke(path, style);
                self.clip_path(&expanded, FillRule::NonZero, *transform)
            }
            Event::FillText {
                text,
                transform,
                paint,
            } => self.draw_text(text, *transform, TextDrawMode::Fill(paint)),
            Event::StrokeText {
                text,
                style,
                transform,
                paint,
            } => self.draw_text(text, *transform, TextDrawMode::Stroke(style, paint)),
            Event::ClipText { text, transform } => {
                self.draw_text(text, *transform, TextDrawMode::Clip)
            }
            Event::ClipStrokeText {
                text,
                style,
                transform,
            } => self.clip_stroke_text(text, style, *transform),
            Event::IgnoreText { text, transform } => {
                self.draw_text(text, *transform, TextDrawMode::Invisible)
            }
            Event::FillShading {
                shading,
                transform,
                alpha,
                params,
            } => self.fill_shading(shading, *transform, *alpha, *params),
            Event::FillImage {
                image,
                transform,
                alpha,
                params,
            } => self.fill_image(image, *transform, *alpha, *params),
            Event::FillStencil {
                image,
                transform,
                paint,
            } => self.fill_stencil(image, *transform, paint),
            Event::ClipStencil { image, transform } => self.clip_stencil(image, *transform),
            Event::PopClip => {
                if self.frame().clip_depth > 0 {
                    self.frame_mut().clip_depth -= 1;
                    self.frame_mut().pop_q();
                }
                Ok(())
            }
            Event::BeginMask(mask) => {
                let to_stream = self.frame().to_stream;
                self.frames.push(StreamFrame::new(
                    FrameKind::Mask(Arc::clone(mask)),
                    to_stream,
                ));
                Ok(())
            }
            Event::EndMask => {
                if let Some(frame) = self.frames.pop() {
                    if let FrameKind::Mask(mask) = &frame.kind {
                        let mask = Arc::clone(mask);
                        self.finish_mask_frame(frame, mask)?;
                    } else {
                        self.frames.push(frame);
                    }
                }
                Ok(())
            }
            Event::BeginGroup(group) => {
                self.frame_mut().close_mcid();
                let to_stream = self.frame().to_stream;
                let form_ref = self.target.allocate()?;
                self.frames.push(StreamFrame::new_group(
                    Arc::clone(group),
                    to_stream,
                    form_ref,
                ));
                Ok(())
            }
            Event::EndGroup => {
                if let Some(frame) = self.frames.pop() {
                    if let FrameKind::Group(group) = &frame.kind {
                        let group = Arc::clone(group);
                        self.finish_group_frame(frame, group)?;
                    } else {
                        self.frames.push(frame);
                    }
                }
                Ok(())
            }
            Event::BeginTile(tile) => {
                let inv = tile.transform.invert().unwrap_or(Matrix::IDENTITY);
                self.frames
                    .push(StreamFrame::new(FrameKind::Tile(Arc::clone(tile)), inv));
                Ok(())
            }
            Event::EndTile => {
                if let Some(frame) = self.frames.pop() {
                    if let FrameKind::Tile(tile) = &frame.kind {
                        let tile = Arc::clone(tile);
                        self.finish_tile_frame(frame, tile)?;
                    } else {
                        self.frames.push(frame);
                    }
                }
                Ok(())
            }
            Event::SetHints(_) => Ok(()),
            Event::SetDefaultColorSpaces(defaults) => {
                let new_gray = match &defaults.gray {
                    Some(gray) => Some(self.resources.color_space(self.target, gray)?.to_object()),
                    None => None,
                };
                let new_rgb = match &defaults.rgb {
                    Some(rgb) => Some(self.resources.color_space(self.target, rgb)?.to_object()),
                    None => None,
                };
                let new_cmyk = match &defaults.cmyk {
                    Some(cmyk) => Some(self.resources.color_space(self.target, cmyk)?.to_object()),
                    None => None,
                };

                let changes_existing = (new_gray.is_some()
                    && new_gray != self.frame().resources.default_gray)
                    || (new_rgb.is_some() && new_rgb != self.frame().resources.default_rgb)
                    || (new_cmyk.is_some() && new_cmyk != self.frame().resources.default_cmyk);

                if !self.frame().content.is_empty() && changes_existing {
                    self.resources.diagnostics().warn(
                        "default color space changed mid-stream; isolating earlier stream operations",
                    );
                    let can_isolate = self.frame().states.len() == 1
                        && self.frame().clip_depth == 0
                        && self.frame().open_mcid.is_none()
                        && self.frame().metatext_depth == 0
                        && self.frame().artifact_depth == 0
                        && self.frame().struct_key.is_none();
                    if can_isolate {
                        let bbox = self.frame().to_stream.transform_rect(self.page_bounds);
                        let prev_default_gray = self.frame().resources.default_gray.clone();
                        let prev_default_rgb = self.frame().resources.default_rgb.clone();
                        let prev_default_cmyk = self.frame().resources.default_cmyk.clone();
                        let old_res = std::mem::take(&mut self.frame_mut().resources).to_dict();
                        let old_content = std::mem::take(&mut self.frame_mut().content);
                        let mut form_dict = Dict::new();
                        form_dict.set("Type", Object::name("XObject"));
                        form_dict.set("Subtype", Object::name("Form"));
                        form_dict.set("BBox", rect_array(bbox));
                        form_dict.set("Resources", old_res);
                        let form_ref = self.target.add(pack(form_dict, old_content))?;
                        let frame = self.frame_mut();
                        frame.resources.default_gray = prev_default_gray;
                        frame.resources.default_rgb = prev_default_rgb;
                        frame.resources.default_cmyk = prev_default_cmyk;
                        let xname = frame.resources.xobject(form_ref);
                        let _ = writeln!(frame.content, "/{xname} Do");
                    }
                    let state = self.frame_mut().state_mut();
                    state.fill_cs = None;
                    state.stroke_cs = None;
                }

                if let Some(cs) = new_gray {
                    self.frame_mut().resources.default_gray = Some(cs);
                }
                if let Some(cs) = new_rgb {
                    self.frame_mut().resources.default_rgb = Some(cs);
                }
                if let Some(cs) = new_cmyk {
                    self.frame_mut().resources.default_cmyk = Some(cs);
                }
                Ok(())
            }
            Event::BeginLayer(name) => {
                let ocg_ref = self.resources.layer(self.target, name)?;
                let prop_name = self.frame_mut().resources.property(ocg_ref);
                self.frame_mut().close_mcid();
                let _ = writeln!(self.frame_mut().content, "/OC /{prop_name} BDC");
                Ok(())
            }
            Event::EndLayer => {
                self.frame_mut().close_mcid();
                self.frame_mut().content.extend_from_slice(b"EMC\n");
                Ok(())
            }
            Event::BeginStructure { role, name, .. } => {
                if !self.can_tag() {
                    return Ok(());
                }
                self.frame_mut().close_mcid();
                if *role == Some(StructureRole::Artifact) || name.as_ref() == "Artifact" {
                    self.frame_mut().artifact_depth += 1;
                    self.frame_mut().had_inner_marks = true;
                    self.frame_mut()
                        .content
                        .extend_from_slice(b"/Artifact BMC\n");
                } else {
                    self.structure.begin_element(
                        *role,
                        name,
                        Some(self.page_ref),
                        StructureAttributes::default(),
                    );
                }
                Ok(())
            }
            Event::EndStructure => {
                if !self.can_tag() {
                    return Ok(());
                }
                self.frame_mut().close_mcid();
                if self.frame().artifact_depth > 0 {
                    self.frame_mut().artifact_depth -= 1;
                    self.frame_mut().content.extend_from_slice(b"EMC\n");
                } else {
                    self.structure.end_element();
                }
                Ok(())
            }
            Event::BeginMetatext { kind, text } => {
                if !self.can_tag() {
                    return Ok(());
                }
                self.structure.set_metatext(*kind, text);
                let key = match kind {
                    MetatextKind::ActualText => "ActualText",
                    MetatextKind::Alternate => "Alt",
                    MetatextKind::Expansion => "E",
                    MetatextKind::Title => "T",
                };
                let mut props = Dict::new();
                props.set(key, PdfString::from_text(text));
                let frame = self.frame_mut();
                frame.content.extend_from_slice(b"/Span ");
                print_dict(&mut frame.content, &props);
                frame.content.extend_from_slice(b" BDC\n");
                frame.metatext_depth += 1;
                frame.had_inner_marks = true;
                Ok(())
            }
            Event::EndMetatext => {
                if !self.can_tag() {
                    return Ok(());
                }
                if self.frame().metatext_depth > 0 {
                    self.frame_mut().close_mcid();
                    self.frame_mut().content.extend_from_slice(b"EMC\n");
                    self.frame_mut().metatext_depth -= 1;
                }
                Ok(())
            }
            _ => Ok(()),
        }
    }

    fn apply_paint(&mut self, paint: &Paint, is_stroke: bool) -> Result<(), WritePdfError> {
        self.apply_color_params(paint.alpha, paint.params, is_stroke)?;
        let cs_ref = self.resources.color_space(self.target, &paint.space)?;
        let mut comps: Vec<f32> = paint.components.to_vec();
        if paint.space.kind() == ColorSpaceKind::Bgr && comps.len() >= 3 {
            comps.swap(0, 2);
        }
        let needed = paint.space.components();
        comps.resize(needed, 0.0);

        let same_cs_and_color = if is_stroke {
            self.frame().state().stroke_cs.as_ref() == Some(&cs_ref)
                && self.frame().state().stroke_color == comps
        } else {
            self.frame().state().fill_cs.as_ref() == Some(&cs_ref)
                && self.frame().state().fill_color == comps
        };
        if same_cs_and_color {
            return Ok(());
        }

        match &cs_ref {
            ColorSpaceRef::Device("DeviceGray") => {
                let op = if is_stroke { "G" } else { "g" };
                let _ = writeln!(
                    self.frame_mut().content,
                    "{} {op}",
                    format_real_f32(comps[0])
                );
            }
            ColorSpaceRef::Device("DeviceRGB") => {
                let op = if is_stroke { "RG" } else { "rg" };
                let _ = writeln!(
                    self.frame_mut().content,
                    "{} {} {} {op}",
                    format_real_f32(comps[0]),
                    format_real_f32(comps[1]),
                    format_real_f32(comps[2]),
                );
            }
            ColorSpaceRef::Device("DeviceCMYK") => {
                let op = if is_stroke { "K" } else { "k" };
                let _ = writeln!(
                    self.frame_mut().content,
                    "{} {} {} {} {op}",
                    format_real_f32(comps[0]),
                    format_real_f32(comps[1]),
                    format_real_f32(comps[2]),
                    format_real_f32(comps[3]),
                );
            }
            ColorSpaceRef::Device(other) => {
                let cs_op = if is_stroke { "CS" } else { "cs" };
                let sc_op = if is_stroke { "SCN" } else { "scn" };
                let frame = self.frame_mut();
                let _ = writeln!(frame.content, "/{other} {cs_op}");
                for &v in &comps {
                    let _ = write!(frame.content, "{} ", format_real_f32(v));
                }
                let _ = writeln!(frame.content, "{sc_op}");
            }
            ColorSpaceRef::Indirect(id) => {
                let same_cs = if is_stroke {
                    self.frame().state().stroke_cs.as_ref() == Some(&cs_ref)
                } else {
                    self.frame().state().fill_cs.as_ref() == Some(&cs_ref)
                };
                let local_name = self.frame_mut().resources.color_space(*id);
                if !same_cs {
                    let cs_op = if is_stroke { "CS" } else { "cs" };
                    let _ = writeln!(self.frame_mut().content, "/{local_name} {cs_op}");
                }
                let sc_op = if is_stroke { "SCN" } else { "scn" };
                let frame = self.frame_mut();
                for &v in &comps {
                    let _ = write!(frame.content, "{} ", format_real_f32(v));
                }
                let _ = writeln!(frame.content, "{sc_op}");
            }
        }
        let state = self.frame_mut().state_mut();
        if is_stroke {
            state.stroke_cs = Some(cs_ref);
            state.stroke_color = comps;
        } else {
            state.fill_cs = Some(cs_ref);
            state.fill_color = comps;
        }
        Ok(())
    }

    fn apply_color_params(
        &mut self,
        alpha: f32,
        params: ColorParams,
        is_stroke: bool,
    ) -> Result<(), WritePdfError> {
        if params.intent != self.frame().state().intent {
            let ri_name = match params.intent {
                RenderingIntent::Perceptual => "Perceptual",
                RenderingIntent::RelativeColorimetric => "RelativeColorimetric",
                RenderingIntent::Saturation => "Saturation",
                RenderingIntent::AbsoluteColorimetric => "AbsoluteColorimetric",
            };
            let _ = writeln!(self.frame_mut().content, "/{ri_name} ri");
            self.frame_mut().state_mut().intent = params.intent;
        }

        let alpha_bits = ExtGStateSpec::quantize(alpha);
        if alpha.clamp(0.0, 1.0) < 1.0 - 1e-6 {
            self.used_transparency = true;
        }
        let op_on = params.overprint != Overprint::Off;
        let opm = u8::from(params.overprint == Overprint::OnPreserveZero);

        let state = self.frame().state();
        let need_fill_alpha = !is_stroke && state.fill_alpha != alpha_bits;
        let need_stroke_alpha = is_stroke && state.stroke_alpha != alpha_bits;
        let need_op_fill = !is_stroke && state.overprint_fill != op_on;
        let need_op_stroke = is_stroke && state.overprint_stroke != op_on;
        let need_opm = op_on && state.overprint_mode != opm;

        if need_fill_alpha || need_stroke_alpha || need_op_fill || need_op_stroke || need_opm {
            let spec = ExtGStateSpec {
                fill_alpha: need_fill_alpha.then_some(alpha_bits),
                stroke_alpha: need_stroke_alpha.then_some(alpha_bits),
                blend_mode: None,
                overprint_fill: need_op_fill.then_some(op_on),
                overprint_stroke: need_op_stroke.then_some(op_on),
                overprint_mode: need_opm.then_some(opm),
                soft_mask: None,
                clear_soft_mask: false,
                text_knockout: None,
            };
            let gs_ref = self.resources.ext_gstate(self.target, spec)?;
            let gs_name = self.frame_mut().resources.ext_gstate(gs_ref);
            let _ = writeln!(self.frame_mut().content, "/{gs_name} gs");
            let state = self.frame_mut().state_mut();
            if need_fill_alpha {
                state.fill_alpha = alpha_bits;
            }
            if need_stroke_alpha {
                state.stroke_alpha = alpha_bits;
            }
            if need_op_fill {
                state.overprint_fill = op_on;
            }
            if need_op_stroke {
                state.overprint_stroke = op_on;
            }
            if need_opm {
                state.overprint_mode = opm;
            }
        }
        Ok(())
    }

    fn apply_stroke_style(&mut self, style: &StrokeStyle) {
        let state = self.frame().state().clone();
        let out = &mut self.frame_mut().content;
        if (style.width - state.line_width).abs() > 1e-6 {
            let _ = writeln!(out, "{} w", format_real_f32(style.width.max(0.0)));
        }
        if style.start_cap != state.line_cap {
            let cap_code = match style.start_cap {
                LineCap::Butt => 0,
                LineCap::Round => 1,
                LineCap::Square => 2,
                LineCap::Triangle => 0,
            };
            let _ = writeln!(out, "{cap_code} J");
        }
        if style.join != state.line_join {
            let join_code = match style.join {
                LineJoin::Miter | LineJoin::MiterClip => 0,
                LineJoin::Round => 1,
                LineJoin::Bevel => 2,
            };
            let _ = writeln!(out, "{join_code} j");
        }
        if (style.miter_limit - state.miter_limit).abs() > 1e-6 && style.miter_limit > 0.0 {
            let _ = writeln!(out, "{} M", format_real_f32(style.miter_limit));
        }
        if style.dashes.as_ref() != state.dashes.as_slice()
            || (style.dash_phase - state.dash_phase).abs() > 1e-6
        {
            out.push(b'[');
            for (i, &d) in style.dashes.iter().enumerate() {
                if i > 0 {
                    out.push(b' ');
                }
                let _ = write!(out, "{}", format_real_f32(d.max(0.0)));
            }
            let _ = writeln!(out, "] {} d", format_real_f32(style.dash_phase));
        }
        let s = self.frame_mut().state_mut();
        s.line_width = style.width;
        s.line_cap = style.start_cap;
        s.line_join = style.join;
        s.miter_limit = style.miter_limit;
        s.dashes = style.dashes.to_vec();
        s.dash_phase = style.dash_phase;
    }

    fn fill_path(
        &mut self,
        path: &Path,
        rule: FillRule,
        transform: Matrix,
        paint: &Paint,
    ) -> Result<(), WritePdfError> {
        if path.is_empty() {
            return Ok(());
        }
        self.ensure_marked_for_draw();
        self.apply_paint(paint, false)?;
        let m = transform.concat(self.frame().to_stream);
        let mapped = path.transformed(m);
        emit_path(&mut self.frame_mut().content, &mapped);
        let op = match rule {
            FillRule::NonZero => b"f\n",
            FillRule::EvenOdd => b"f*\n" as &[u8],
        };
        self.frame_mut().content.extend_from_slice(op);
        Ok(())
    }

    fn stroke_path(
        &mut self,
        path: &Path,
        style: &StrokeStyle,
        transform: Matrix,
        paint: &Paint,
    ) -> Result<(), WritePdfError> {
        if path.is_empty() {
            return Ok(());
        }
        if needs_expansion(style) {
            let expanded = expand_stroke(path, style);
            return self.fill_path(&expanded, FillRule::NonZero, transform, paint);
        }
        let m = transform.concat(self.frame().to_stream);
        let need_cm = m != Matrix::IDENTITY;
        if need_cm {
            self.frame_mut().push_q();
            emit_cm(&mut self.frame_mut().content, m);
        }
        self.ensure_marked_for_draw();
        self.apply_paint(paint, true)?;
        self.apply_stroke_style(style);
        emit_path(&mut self.frame_mut().content, path);
        self.frame_mut().content.extend_from_slice(b"S\n");
        if need_cm {
            self.frame_mut().pop_q();
        }
        Ok(())
    }

    fn clip_path(
        &mut self,
        path: &Path,
        rule: FillRule,
        transform: Matrix,
    ) -> Result<(), WritePdfError> {
        self.frame_mut().push_q();
        self.frame_mut().clip_depth += 1;
        let m = transform.concat(self.frame().to_stream);
        let mapped = path.transformed(m);
        if mapped.is_empty() {
            // An empty clip path clips everything out.
            self.frame_mut()
                .content
                .extend_from_slice(b"0 0 0 0 re W n\n");
        } else {
            emit_path(&mut self.frame_mut().content, &mapped);
            let op = match rule {
                FillRule::NonZero => b"W n\n" as &[u8],
                FillRule::EvenOdd => b"W* n\n",
            };
            self.frame_mut().content.extend_from_slice(op);
        }
        Ok(())
    }

    fn draw_text(
        &mut self,
        text: &Text,
        transform: Matrix,
        mode: TextDrawMode<'_>,
    ) -> Result<(), WritePdfError> {
        if text.is_empty() {
            return Ok(());
        }
        self.resources.conformance.has_text = true;

        // If stroking with a style PDF lacks (Triangle cap / MiterClip / distinct caps), expand
        // glyph outlines and also emit invisible text so copy/search keeps working.
        if let TextDrawMode::Stroke(style, paint) = mode
            && needs_expansion(style)
        {
            self.emit_expanded_stroke_text(text, style, transform, paint)?;
            return self.draw_text(text, transform, TextDrawMode::Invisible);
        }

        let is_clip = matches!(mode, TextDrawMode::Clip);
        if is_clip {
            self.frame_mut().push_q();
            self.frame_mut().clip_depth += 1;
        } else {
            self.ensure_marked_for_draw();
        }

        let to_stream = self.frame().to_stream;
        let page_to_stream = transform.concat(to_stream);

        // For stroked text (`1 Tr`), PDF evaluates line width `w` and dash array `d` in user space
        // governed by the CTM (not `Tm`), so emit `q ... cm ... Q` just as `stroke_path` does.
        let need_stroke_cm =
            matches!(mode, TextDrawMode::Stroke(..)) && page_to_stream != Matrix::IDENTITY;
        if need_stroke_cm {
            self.frame_mut().push_q();
            emit_cm(&mut self.frame_mut().content, page_to_stream);
        }

        let tr_code: u8 = match mode {
            TextDrawMode::Fill(paint) => {
                self.apply_paint(paint, false)?;
                0
            }
            TextDrawMode::Stroke(style, paint) => {
                self.apply_paint(paint, true)?;
                self.apply_stroke_style(style);
                1
            }
            TextDrawMode::Invisible => 3,
            TextDrawMode::Clip => 7,
        };

        let span_to_stream = if matches!(mode, TextDrawMode::Stroke(..)) {
            Matrix::IDENTITY
        } else {
            page_to_stream
        };

        if is_clip {
            // Keep all spans of a single ClipText inside one `BT 7 Tr ... ET` so their glyph
            // paths union rather than intersect.
            self.frame_mut().content.extend_from_slice(b"BT\n");
            if self.frame().state().text_mode != 7 {
                self.frame_mut().content.extend_from_slice(b"7 Tr\n");
                self.frame_mut().state_mut().text_mode = 7;
            }
            for span in &text.spans {
                if span.glyphs.is_empty() {
                    continue;
                }
                self.emit_span_text(span, span_to_stream, 7, true, None)?;
            }
            self.frame_mut().content.extend_from_slice(b"ET\n");
            return Ok(());
        }

        for span in &text.spans {
            if span.glyphs.is_empty() {
                continue;
            }
            if let Some(lang) = &span.language {
                self.structure.set_language(lang);
            }

            // First emit any color glyphs (COLR vector paint or color bitmaps) for FillText.
            if let (TextDrawMode::Fill(paint), TextFont::Font(font)) = (mode, &span.font) {
                let mut has_color_glyph = false;
                for glyph in &span.glyphs {
                    if let Some(gid) = glyph.id
                        && font.color_glyph(gid).is_some()
                    {
                        has_color_glyph = true;
                        break;
                    }
                }
                if has_color_glyph {
                    let mut color_painted = vec![false; span.glyphs.len()];
                    for (idx, glyph) in span.glyphs.iter().enumerate() {
                        if let Some(gid) = glyph.id
                            && let Some(cg) = font.color_glyph(gid)
                        {
                            let gm = span.glyph_matrix(glyph).concat(page_to_stream);
                            color_painted[idx] = self.emit_color_glyph(&cg, gm, paint)?;
                        }
                    }
                    // Ensure foreground fill paint is active for any plain/fallback glyphs (`0 Tr`)
                    // while glyphs already painted in color are emitted as `3 Tr` searchable text.
                    self.apply_paint(paint, false)?;
                    self.emit_span_text(span, span_to_stream, 0, false, Some(&color_painted))?;
                    continue;
                }
            }

            self.emit_span_text(span, span_to_stream, tr_code, false, None)?;
        }
        if need_stroke_cm {
            self.frame_mut().pop_q();
        }
        Ok(())
    }

    fn emit_span_text(
        &mut self,
        span: &TextSpan,
        page_to_stream: Matrix,
        tr_code: u8,
        shared_bt: bool,
        color_painted: Option<&[bool]>,
    ) -> Result<(), WritePdfError> {
        let mut active_font_ref: Option<ObjRef> = None;
        let mut in_bt = shared_bt;
        let mut current_tm_origin: Option<Point> = None;
        let mut expected_em_pos: f32 = 0.0;
        let mut pending_tj: Vec<TjItem> = Vec::new();
        let linear_inv = span.matrix.invert();
        let is_vertical = span.writing_mode == WritingMode::Vertical;

        let flush_tj = |out: &mut Vec<u8>, items: &mut Vec<TjItem>| {
            if items.is_empty() {
                return;
            }
            if items.len() == 1
                && let TjItem::Hex(bytes) = &items[0]
            {
                print_string(out, &PdfString::new_hex(bytes));
                out.extend_from_slice(b" Tj\n");
                items.clear();
                return;
            }
            out.push(b'[');
            for item in items.drain(..) {
                match item {
                    TjItem::Hex(bytes) => print_string(out, &PdfString::new_hex(bytes)),
                    TjItem::Adjust(adj) => {
                        let _ = write!(out, " {} ", format_real_f32(adj));
                    }
                }
            }
            out.extend_from_slice(b"] TJ\n");
        };

        for (glyph_idx, glyph) in span.glyphs.iter().enumerate() {
            let gid = glyph.id.unwrap_or(GlyphId::NOTDEF);
            let gtext = span.glyph_text(glyph);
            let encoded = match &span.font {
                TextFont::Font(font) => self.fonts.record_font_glyph(
                    self.target,
                    font,
                    span.writing_mode,
                    gid,
                    glyph.advance,
                    gtext,
                )?,
                TextFont::Program(program) => {
                    let resources = &mut *self.resources;
                    let structure = &mut *self.structure;
                    let page_ref = self.page_ref;
                    self.fonts.record_program_glyph(
                        self.target,
                        program,
                        gid,
                        glyph.advance,
                        gtext,
                        |target, type3_resources, drawing, width_1000, bbox_1000| {
                            render_type3_drawing(
                                target,
                                resources,
                                structure,
                                page_ref,
                                type3_resources,
                                drawing,
                                width_1000,
                                bbox_1000,
                            )
                        },
                    )?
                }
            };

            let want_tr = if color_painted
                .and_then(|flags| flags.get(glyph_idx))
                .copied()
                .unwrap_or(false)
            {
                3
            } else {
                tr_code
            };

            let wrap_actual = !shared_bt && encoded.needs_actual_text && !gtext.is_empty();
            if wrap_actual {
                flush_tj(&mut self.frame_mut().content, &mut pending_tj);
                if in_bt {
                    self.frame_mut().content.extend_from_slice(b"ET\n");
                    in_bt = false;
                }
                let mut props = Dict::new();
                props.set("ActualText", PdfString::from_text(gtext));
                let frame = self.frame_mut();
                frame.content.extend_from_slice(b"/Span ");
                print_dict(&mut frame.content, &props);
                frame.content.extend_from_slice(b" BDC\n");
            }

            if !in_bt {
                self.frame_mut().content.extend_from_slice(b"BT\n");
                in_bt = true;
                active_font_ref = None;
                current_tm_origin = None;
            }
            if self.frame().state().text_mode != want_tr {
                flush_tj(&mut self.frame_mut().content, &mut pending_tj);
                let _ = writeln!(self.frame_mut().content, "{want_tr} Tr");
                self.frame_mut().state_mut().text_mode = want_tr;
            }

            if active_font_ref != Some(encoded.font_ref) {
                flush_tj(&mut self.frame_mut().content, &mut pending_tj);
                let font_name = self.frame_mut().resources.font(encoded.font_ref);
                let _ = writeln!(self.frame_mut().content, "/{font_name} 1 Tf");
                active_font_ref = Some(encoded.font_ref);
            }

            let mut need_new_tm = current_tm_origin.is_none();
            let mut tj_adjust: Option<f32> = None;

            if let (Some(base_origin), Some(inv)) = (current_tm_origin, linear_inv) {
                let delta_text = Point::new(
                    glyph.origin.x - base_origin.x,
                    glyph.origin.y - base_origin.y,
                );
                let delta_em = inv.transform_vector(delta_text);
                if !is_vertical {
                    if delta_em.y.abs() > 1e-3 {
                        need_new_tm = true;
                    } else {
                        let diff = delta_em.x - expected_em_pos;
                        if diff.abs() > 1e-4 {
                            // Positive TJ adjustment moves left; negate delta_em.x * 1000.
                            tj_adjust = Some(-diff * 1000.0);
                        }
                    }
                } else if delta_em.x.abs() > 1e-3 {
                    need_new_tm = true;
                } else {
                    let diff = (-delta_em.y) - expected_em_pos;
                    if diff.abs() > 1e-4 {
                        tj_adjust = Some(-diff * 1000.0);
                    }
                }
            }

            if need_new_tm {
                flush_tj(&mut self.frame_mut().content, &mut pending_tj);
                let tm = span.glyph_matrix(glyph).concat(page_to_stream);
                emit_tm(&mut self.frame_mut().content, tm);
                current_tm_origin = Some(glyph.origin);
                expected_em_pos = 0.0;
            } else if let Some(adj) = tj_adjust {
                pending_tj.push(TjItem::Adjust(adj));
                expected_em_pos -= adj / 1000.0;
            }

            let slice = &encoded.bytes[..encoded.byte_len];
            match pending_tj.last_mut() {
                Some(TjItem::Hex(buf)) => buf.extend_from_slice(slice),
                _ => pending_tj.push(TjItem::Hex(slice.to_vec())),
            }
            expected_em_pos += encoded.declared_width_1000 / 1000.0;

            if wrap_actual {
                flush_tj(&mut self.frame_mut().content, &mut pending_tj);
                self.frame_mut().content.extend_from_slice(b"ET\nEMC\n");
                in_bt = false;
                active_font_ref = None;
                current_tm_origin = None;
            }
        }

        flush_tj(&mut self.frame_mut().content, &mut pending_tj);
        if in_bt && !shared_bt {
            self.frame_mut().content.extend_from_slice(b"ET\n");
        }
        Ok(())
    }

    fn emit_expanded_stroke_text(
        &mut self,
        text: &Text,
        style: &StrokeStyle,
        transform: Matrix,
        paint: &Paint,
    ) -> Result<(), WritePdfError> {
        for span in &text.spans {
            let TextFont::Font(font) = &span.font else {
                continue;
            };
            for glyph in &span.glyphs {
                if let Some(gid) = glyph.id
                    && let Some(outline) = font.outline(gid)
                {
                    let gm = span.glyph_matrix(glyph);
                    let in_text_space = outline.transformed(gm);
                    let expanded = expand_stroke(&in_text_space, style);
                    self.fill_path(&expanded, FillRule::NonZero, transform, paint)?;
                }
            }
        }
        Ok(())
    }

    fn clip_stroke_text(
        &mut self,
        text: &Text,
        style: &StrokeStyle,
        transform: Matrix,
    ) -> Result<(), WritePdfError> {
        let mut combined = Path::new();
        for span in &text.spans {
            let TextFont::Font(font) = &span.font else {
                continue;
            };
            for glyph in &span.glyphs {
                if let Some(gid) = glyph.id
                    && let Some(outline) = font.outline(gid)
                {
                    let gm = span.glyph_matrix(glyph);
                    let expanded = expand_stroke(&outline.transformed(gm), style);
                    combined.append(&expanded);
                }
            }
        }
        self.clip_path(&combined, FillRule::NonZero, transform)
    }

    /// Renders a COLR vector paint or bitmap color glyph directly into the current stream.
    /// Returns `Ok(true)` if the color glyph painted visual content, or `Ok(false)` when the
    /// caller should fall back to painting the normal outline glyph (`0 Tr`).
    fn emit_color_glyph(
        &mut self,
        color_glyph: &ColorGlyph,
        glyph_to_stream: Matrix,
        foreground: &Paint,
    ) -> Result<bool, WritePdfError> {
        match color_glyph {
            ColorGlyph::Paint(nodes) => {
                self.frame_mut().push_q();
                emit_cm(&mut self.frame_mut().content, glyph_to_stream);
                self.emit_colr_nodes(nodes, foreground, Rect::new(-1.0, -1.0, 2.0, 2.0))?;
                self.frame_mut().pop_q();
                Ok(true)
            }
            ColorGlyph::Bitmap(bitmap) => {
                let (w, h, rgba) = match &bitmap.pixels {
                    BitmapPixels::Png(png_bytes) => {
                        let decoded = decode_image(png_bytes, &DecodeOptions::default())?;
                        let pixels =
                            (decoded.width as usize).saturating_mul(decoded.height as usize);
                        let mut out = Vec::with_capacity(pixels * 4);
                        let comps = decoded.model.components();
                        let has_alpha = decoded.alpha != AlphaMode::None;
                        let stride = comps + usize::from(has_alpha);
                        for y in 0..decoded.height {
                            if let Some(row) = decoded.row(y) {
                                for px in row.chunks_exact(stride) {
                                    let (r, g, b) = match comps {
                                        1 => (px[0], px[0], px[0]),
                                        _ => (px[0], px[1], px[2]),
                                    };
                                    let a = if has_alpha { px[comps] } else { 255 };
                                    out.extend_from_slice(&[r, g, b, a]);
                                }
                            }
                        }
                        (decoded.width, decoded.height, out)
                    }
                    BitmapPixels::Rgba(premul) => {
                        // Unpremultiply alpha for straight PDF SMask image.
                        let mut straight = Vec::with_capacity(premul.len());
                        for px in premul.as_chunks::<4>().0 {
                            let a = u16::from(px[3]);
                            if a == 0 || a == 255 {
                                straight.extend_from_slice(px);
                            } else {
                                let un = |c: u8| ((u16::from(c) * 255 + a / 2) / a).min(255) as u8;
                                straight.extend_from_slice(&[
                                    un(px[0]),
                                    un(px[1]),
                                    un(px[2]),
                                    px[3],
                                ]);
                            }
                        }
                        (bitmap.width, bitmap.height, straight)
                    }
                    _ => return Ok(false),
                };
                if w == 0 || h == 0 {
                    return Ok(false);
                }
                if rgba.as_chunks::<4>().0.iter().any(|px| px[3] < 255) {
                    self.used_transparency = true;
                }
                let img_ref = self.resources.rgba_image(self.target, w, h, &rgba)?;
                let xname = self.frame_mut().resources.xobject(img_ref);
                let b = bitmap.bounds;
                let bw = if b.width().is_finite() && b.width().abs() > 1e-6 {
                    b.width()
                } else {
                    1.0
                };
                let bh = if b.height().is_finite() && b.height().abs() > 1e-6 {
                    b.height()
                } else {
                    1.0
                };
                let bx = if b.x0.is_finite() { b.x0 } else { 0.0 };
                let by = if b.y0.is_finite() { b.y0 } else { 0.0 };
                let place = Matrix::new(bw, 0.0, 0.0, bh, bx, by).concat(glyph_to_stream);
                self.frame_mut().push_q();
                emit_cm(&mut self.frame_mut().content, place);
                let _ = writeln!(self.frame_mut().content, "/{xname} Do");
                self.frame_mut().pop_q();
                Ok(true)
            }
            ColorGlyph::Svg(_) => {
                self.resources.diagnostics().warn(
                    "SVG color glyph cannot be vectorized inside rupdf-pdf; falling back to text",
                );
                Ok(false)
            }
            _ => Ok(false),
        }
    }

    fn emit_colr_nodes(
        &mut self,
        nodes: &[PaintNode],
        foreground: &Paint,
        clip_hint: Rect,
    ) -> Result<(), WritePdfError> {
        for node in nodes {
            match node {
                PaintNode::Transform(m, children) => {
                    self.frame_mut().push_q();
                    emit_cm(&mut self.frame_mut().content, *m);
                    self.emit_colr_nodes(children, foreground, clip_hint)?;
                    self.frame_mut().pop_q();
                }
                PaintNode::ClipPath(path, children) => {
                    self.frame_mut().push_q();
                    emit_path(&mut self.frame_mut().content, path);
                    self.frame_mut().content.extend_from_slice(b"W n\n");
                    let b = path.bounds();
                    let next_clip = if b.is_valid() { b } else { clip_hint };
                    self.emit_colr_nodes(children, foreground, next_clip)?;
                    self.frame_mut().pop_q();
                }
                PaintNode::ClipRect(rect, children) => {
                    self.frame_mut().push_q();
                    let _ = writeln!(
                        self.frame_mut().content,
                        "{} {} {} {} re W n",
                        format_real_f32(rect.x0),
                        format_real_f32(rect.y0),
                        format_real_f32(rect.width()),
                        format_real_f32(rect.height()),
                    );
                    self.emit_colr_nodes(children, foreground, *rect)?;
                    self.frame_mut().pop_q();
                }
                PaintNode::Layer(mode, children) => {
                    let blend = composite_to_blend(*mode);
                    self.frame_mut().push_q();
                    if blend != BlendMode::Normal {
                        self.used_transparency = true;
                        let gs_ref = self.resources.ext_gstate(
                            self.target,
                            ExtGStateSpec {
                                fill_alpha: None,
                                stroke_alpha: None,
                                blend_mode: Some(blend),
                                overprint_fill: None,
                                overprint_stroke: None,
                                overprint_mode: None,
                                soft_mask: None,
                                clear_soft_mask: false,
                                text_knockout: None,
                            },
                        )?;
                        let gs_name = self.frame_mut().resources.ext_gstate(gs_ref);
                        let _ = writeln!(self.frame_mut().content, "/{gs_name} gs");
                    }
                    self.emit_colr_nodes(children, foreground, clip_hint)?;
                    self.frame_mut().pop_q();
                }
                PaintNode::Fill(brush) => {
                    self.emit_colr_brush(brush, foreground, clip_hint)?;
                }
                _ => {}
            }
        }
        Ok(())
    }

    fn emit_colr_brush(
        &mut self,
        brush: &PaintBrush,
        foreground: &Paint,
        clip_hint: Rect,
    ) -> Result<(), WritePdfError> {
        match brush {
            PaintBrush::Solid(color) => {
                let (rgb, alpha) = resolve_glyph_color(*color, foreground);
                let paint = Paint::rgb(rgb[0], rgb[1], rgb[2]).with_alpha(alpha);
                self.apply_paint(&paint, false)?;
                let _ = writeln!(
                    self.frame_mut().content,
                    "{} {} {} {} re f",
                    format_real_f32(clip_hint.x0),
                    format_real_f32(clip_hint.y0),
                    format_real_f32(clip_hint.width()),
                    format_real_f32(clip_hint.height()),
                );
            }
            PaintBrush::Linear {
                start,
                end,
                stops,
                extend,
            } => {
                let func = Arc::new(StopsFunction {
                    stops: resolve_stops(stops, foreground),
                    extend: *extend,
                });
                let shading = Shading {
                    space: ColorSpace::device_rgb(),
                    background: None,
                    bbox: Some(clip_hint),
                    matrix: Matrix::IDENTITY,
                    kind: ShadingKind::Axial {
                        start: *start,
                        end: *end,
                        domain: [0.0, 1.0],
                        extend_start: true,
                        extend_end: true,
                        color: func,
                    },
                };
                let sh_ref = self.resources.shading(self.target, &shading)?;
                let sh_name = self.frame_mut().resources.shading(sh_ref);
                let _ = writeln!(self.frame_mut().content, "/{sh_name} sh");
            }
            PaintBrush::Radial {
                start,
                start_radius,
                end,
                end_radius,
                stops,
                extend,
            } => {
                let func = Arc::new(StopsFunction {
                    stops: resolve_stops(stops, foreground),
                    extend: *extend,
                });
                let shading = Shading {
                    space: ColorSpace::device_rgb(),
                    background: None,
                    bbox: Some(clip_hint),
                    matrix: Matrix::IDENTITY,
                    kind: ShadingKind::Radial {
                        start: *start,
                        start_radius: start_radius.max(0.0),
                        end: *end,
                        end_radius: end_radius.max(0.0),
                        domain: [0.0, 1.0],
                        extend_start: true,
                        extend_end: true,
                        color: func,
                    },
                };
                let sh_ref = self.resources.shading(self.target, &shading)?;
                let sh_name = self.frame_mut().resources.shading(sh_ref);
                let _ = writeln!(self.frame_mut().content, "/{sh_name} sh");
            }
            PaintBrush::Sweep {
                center,
                start_angle,
                end_angle,
                stops,
                extend,
            } => {
                let func = Arc::new(SweepFunction {
                    center: *center,
                    start_angle: *start_angle,
                    end_angle: *end_angle,
                    stops: resolve_stops(stops, foreground),
                    extend: *extend,
                });
                let shading = Shading {
                    space: ColorSpace::device_rgb(),
                    background: None,
                    bbox: Some(clip_hint),
                    matrix: Matrix::IDENTITY,
                    kind: ShadingKind::Function {
                        domain: clip_hint,
                        matrix: Matrix::IDENTITY,
                        color: func,
                    },
                };
                let sh_ref = self.resources.shading(self.target, &shading)?;
                let sh_name = self.frame_mut().resources.shading(sh_ref);
                let _ = writeln!(self.frame_mut().content, "/{sh_name} sh");
            }
            _ => {}
        }
        Ok(())
    }

    fn fill_shading(
        &mut self,
        shading: &Shading,
        transform: Matrix,
        alpha: f32,
        params: ColorParams,
    ) -> Result<(), WritePdfError> {
        let sh_ref = self.resources.shading(self.target, shading)?;
        let m = shading
            .matrix
            .concat(transform)
            .concat(self.frame().to_stream);
        self.frame_mut().push_q();
        self.ensure_marked_for_draw();
        self.apply_color_params(alpha, params, false)?;
        if m != Matrix::IDENTITY {
            emit_cm(&mut self.frame_mut().content, m);
        }
        let sh_name = self.frame_mut().resources.shading(sh_ref);
        let _ = writeln!(self.frame_mut().content, "/{sh_name} sh");
        self.frame_mut().pop_q();
        Ok(())
    }

    fn fill_image(
        &mut self,
        image: &Image,
        transform: Matrix,
        alpha: f32,
        params: ColorParams,
    ) -> Result<(), WritePdfError> {
        let img_ref = self.resources.image(self.target, image, false)?;
        let m = transform.concat(self.frame().to_stream);
        self.frame_mut().push_q();
        self.ensure_marked_for_draw();
        self.apply_color_params(alpha, params, false)?;
        emit_cm(&mut self.frame_mut().content, m);
        let xname = self.frame_mut().resources.xobject(img_ref);
        let _ = writeln!(self.frame_mut().content, "/{xname} Do");
        self.frame_mut().pop_q();
        Ok(())
    }

    fn fill_stencil(
        &mut self,
        image: &Image,
        transform: Matrix,
        paint: &Paint,
    ) -> Result<(), WritePdfError> {
        let img_ref = self.resources.image(self.target, image, true)?;
        let m = transform.concat(self.frame().to_stream);
        self.frame_mut().push_q();
        self.ensure_marked_for_draw();
        self.apply_paint(paint, false)?;
        emit_cm(&mut self.frame_mut().content, m);
        let xname = self.frame_mut().resources.xobject(img_ref);
        let _ = writeln!(self.frame_mut().content, "/{xname} Do");
        self.frame_mut().pop_q();
        Ok(())
    }

    fn clip_stencil(&mut self, image: &Image, transform: Matrix) -> Result<(), WritePdfError> {
        // Represent stencil clip as an Alpha SoftMask Form XObject holding the stencil drawn opaque.
        let img_ref = self.resources.image(self.target, image, true)?;
        let to_stream = self.frame().to_stream;
        let m = transform.concat(to_stream);
        let bbox = m.transform_rect(Rect::new(0.0, 0.0, 1.0, 1.0));
        let mut form_res = LocalResources::default();
        let xname = form_res.xobject(img_ref);
        let mut form_content = Vec::new();
        form_content.extend_from_slice(b"0 g\n");
        emit_cm(&mut form_content, m);
        let _ = writeln!(form_content, "/{xname} Do");

        let mut grp = Dict::new();
        grp.set("Type", Object::name("Group"));
        grp.set("S", Object::name("Transparency"));
        grp.set("I", true);
        let mut form_dict = Dict::new();
        form_dict.set("Type", Object::name("XObject"));
        form_dict.set("Subtype", Object::name("Form"));
        form_dict.set("BBox", rect_array(bbox));
        form_dict.set("Group", grp);
        form_dict.set("Resources", form_res.to_dict());
        let form_ref = self.target.add(pack(form_dict, form_content))?;

        let mut smask = Dict::new();
        smask.set("Type", Object::name("Mask"));
        smask.set("S", Object::name("Alpha"));
        smask.set("G", form_ref);
        let smask_ref = self.target.add(smask)?;
        self.used_transparency = true;

        let gs_ref = self.resources.ext_gstate(
            self.target,
            ExtGStateSpec {
                fill_alpha: None,
                stroke_alpha: None,
                blend_mode: None,
                overprint_fill: None,
                overprint_stroke: None,
                overprint_mode: None,
                soft_mask: Some(smask_ref),
                clear_soft_mask: false,
                text_knockout: None,
            },
        )?;
        self.frame_mut().push_q();
        self.frame_mut().clip_depth += 1;
        let gs_name = self.frame_mut().resources.ext_gstate(gs_ref);
        let _ = writeln!(self.frame_mut().content, "/{gs_name} gs");
        Ok(())
    }

    fn finish_group_frame(
        &mut self,
        mut frame: StreamFrame,
        group: Arc<Group>,
    ) -> Result<(), WritePdfError> {
        frame.close_mcid();
        while frame.metatext_depth > 0 {
            frame.content.extend_from_slice(b"EMC\n");
            frame.metatext_depth -= 1;
        }
        while frame.artifact_depth > 0 {
            frame.content.extend_from_slice(b"EMC\n");
            frame.artifact_depth -= 1;
        }
        while frame.states.len() > 1 {
            frame.pop_q();
        }
        let had_inner_marks = frame.had_inner_marks;
        let content_empty = frame.content.is_empty();
        let bbox = effective_bbox(
            group.area,
            group.transform.concat(frame.to_stream),
            self.page_bounds,
            frame.to_stream,
        );

        let mut grp = Dict::new();
        grp.set("Type", Object::name("Group"));
        grp.set("S", Object::name("Transparency"));
        if let Some(space) = &group.space {
            let cs_ref = self.resources.color_space(self.target, space)?;
            grp.set("CS", cs_ref.to_object());
        }
        if group.isolated {
            grp.set("I", true);
        }
        if group.knockout {
            grp.set("K", true);
        }

        let mut form_dict = Dict::new();
        form_dict.set("Type", Object::name("XObject"));
        form_dict.set("Subtype", Object::name("Form"));
        form_dict.set("BBox", rect_array(bbox));
        form_dict.set("Group", grp);
        form_dict.set("Resources", frame.resources.to_dict());
        if let Some(sk) = frame.struct_key {
            form_dict.set("StructParents", sk);
        }
        let packed = pack(form_dict, frame.content);
        let form_ref = match frame.form_ref {
            Some(pre) => {
                self.target.put(pre, packed.into())?;
                pre
            }
            None => self.target.add(packed)?,
        };

        self.resources.conformance.uses_transparency = true;
        self.used_transparency = true;
        self.frame_mut().push_q();
        if had_inner_marks {
            self.frame_mut().had_inner_marks = true;
        } else if !content_empty {
            self.ensure_marked_for_draw();
        }
        let alpha_bits = ExtGStateSpec::quantize(group.alpha);
        let need_bm = group.blend_mode != self.frame().state().blend_mode;
        let need_ca = alpha_bits != self.frame().state().fill_alpha;
        let need_stroke_ca = alpha_bits != self.frame().state().stroke_alpha;
        if need_bm || need_ca || need_stroke_ca {
            let gs_ref = self.resources.ext_gstate(
                self.target,
                ExtGStateSpec {
                    fill_alpha: need_ca.then_some(alpha_bits),
                    stroke_alpha: need_stroke_ca.then_some(alpha_bits),
                    blend_mode: need_bm.then_some(group.blend_mode),
                    overprint_fill: None,
                    overprint_stroke: None,
                    overprint_mode: None,
                    soft_mask: None,
                    clear_soft_mask: false,
                    text_knockout: None,
                },
            )?;
            let gs_name = self.frame_mut().resources.ext_gstate(gs_ref);
            let _ = writeln!(self.frame_mut().content, "/{gs_name} gs");
        }
        let xname = self.frame_mut().resources.xobject(form_ref);
        let _ = writeln!(self.frame_mut().content, "/{xname} Do");
        self.frame_mut().pop_q();
        Ok(())
    }

    fn finish_mask_frame(
        &mut self,
        mut frame: StreamFrame,
        mask: Arc<Mask>,
    ) -> Result<(), WritePdfError> {
        frame.close_mcid();
        while frame.states.len() > 1 {
            frame.pop_q();
        }
        let bbox = effective_bbox(
            mask.area,
            mask.transform.concat(frame.to_stream),
            self.page_bounds,
            frame.to_stream,
        );

        let mut grp = Dict::new();
        grp.set("Type", Object::name("Group"));
        grp.set("S", Object::name("Transparency"));
        grp.set("I", true);

        let mut smask = Dict::new();
        smask.set("Type", Object::name("Mask"));
        match &mask.kind {
            MaskKind::Alpha => {
                smask.set("S", Object::name("Alpha"));
            }
            MaskKind::Luminosity(backdrop) => {
                smask.set("S", Object::name("Luminosity"));
                if let Some(bc) = backdrop {
                    let cs_ref = self.resources.color_space(self.target, &bc.space)?;
                    grp.set("CS", cs_ref.to_object());
                    smask.set("BC", f32_array(&bc.components));
                } else {
                    grp.set("CS", Object::name("DeviceRGB"));
                }
            }
        }
        if let Some(transfer) = &mask.transfer {
            let tr_ref = self.resources.sample_function_1d(
                self.target,
                [0.0, 1.0],
                &[[0.0, 1.0]],
                transfer.as_ref(),
            )?;
            smask.set("TR", tr_ref);
        }

        let mut form_dict = Dict::new();
        form_dict.set("Type", Object::name("XObject"));
        form_dict.set("Subtype", Object::name("Form"));
        form_dict.set("BBox", rect_array(bbox));
        form_dict.set("Group", grp);
        form_dict.set("Resources", frame.resources.to_dict());
        let form_ref = self.target.add(pack(form_dict, frame.content))?;
        smask.set("G", form_ref);
        let smask_ref = self.target.add(smask)?;

        self.resources.conformance.uses_transparency = true;
        self.used_transparency = true;
        let gs_ref = self.resources.ext_gstate(
            self.target,
            ExtGStateSpec {
                fill_alpha: None,
                stroke_alpha: None,
                blend_mode: None,
                overprint_fill: None,
                overprint_stroke: None,
                overprint_mode: None,
                soft_mask: Some(smask_ref),
                clear_soft_mask: false,
                text_knockout: None,
            },
        )?;
        self.frame_mut().push_q();
        self.frame_mut().clip_depth += 1;
        // Clip to mask.area per rupdf-display contract (nothing shows outside Mask::area).
        if mask.area.is_valid() && !mask.area.is_infinite() {
            let _ = writeln!(
                self.frame_mut().content,
                "{} {} {} {} re W n",
                format_real_f32(bbox.x0),
                format_real_f32(bbox.y0),
                format_real_f32(bbox.width()),
                format_real_f32(bbox.height()),
            );
        }
        let gs_name = self.frame_mut().resources.ext_gstate(gs_ref);
        let _ = writeln!(self.frame_mut().content, "/{gs_name} gs");
        Ok(())
    }

    fn finish_tile_frame(
        &mut self,
        mut frame: StreamFrame,
        tile: Arc<Tile>,
    ) -> Result<(), WritePdfError> {
        frame.close_mcid();
        while frame.states.len() > 1 {
            frame.pop_q();
        }
        if tile.cell.is_empty() || tile.x_step.abs() <= 1e-5 || tile.y_step.abs() <= 1e-5 {
            return Ok(());
        }
        let pat_matrix = tile.transform.concat(self.frame().to_stream);
        let mut dict = Dict::new();
        dict.set("Type", Object::name("Pattern"));
        dict.set("PatternType", 1);
        dict.set("PaintType", 1); // Colored tiling pattern
        dict.set("TilingType", 1);
        dict.set("BBox", rect_array(tile.cell));
        dict.set("XStep", real32(tile.x_step.abs()));
        dict.set("YStep", real32(tile.y_step.abs()));
        if pat_matrix != Matrix::IDENTITY {
            dict.set("Matrix", matrix_array(pat_matrix));
        }
        dict.set("Resources", frame.resources.to_dict());
        let pat_ref = self
            .resources
            .pattern(self.target, pack(dict, frame.content))?;

        let fill_rect = effective_bbox(
            tile.area,
            pat_matrix,
            self.page_bounds,
            self.frame().to_stream,
        );
        self.frame_mut().push_q();
        self.ensure_marked_for_draw();
        let pat_name = self.frame_mut().resources.pattern(pat_ref);
        let _ = writeln!(
            self.frame_mut().content,
            "/Pattern cs /{pat_name} scn {} {} {} {} re f",
            format_real_f32(fill_rect.x0),
            format_real_f32(fill_rect.y0),
            format_real_f32(fill_rect.width()),
            format_real_f32(fill_rect.height()),
        );
        self.frame_mut().pop_q();
        Ok(())
    }
}

impl<T: Target + ?Sized> Device for PageDevice<'_, T> {
    fn event(&mut self, event: &Event) -> Result<(), DeviceError> {
        self.handle_event(event).map_err(DeviceError::from)
    }

    fn finish(&mut self) -> Result<(), DeviceError> {
        Ok(())
    }
}

#[derive(Clone, Copy)]
enum TextDrawMode<'a> {
    Fill(&'a Paint),
    Stroke(&'a StrokeStyle, &'a Paint),
    Clip,
    Invisible,
}

enum TjItem {
    Hex(Vec<u8>),
    Adjust(f32),
}

#[allow(clippy::too_many_arguments)]
fn render_type3_drawing<T: Target + ?Sized>(
    target: &mut T,
    resources: &mut ResourceStore,
    structure: &mut StructureBuilder,
    page_ref: ObjRef,
    type3_resources: &mut LocalResources,
    drawing: &GlyphDrawing,
    width_1000: f32,
    bbox_1000: Rect,
) -> Result<Vec<u8>, WritePdfError> {
    let mut local_fonts = FontStore::new(false);
    let (prefix, list) = match drawing {
        GlyphDrawing::Shape(list) => (
            format!(
                "{} 0 {} {} {} {} d1\n",
                format_real_f32(width_1000),
                format_real_f32(bbox_1000.x0),
                format_real_f32(bbox_1000.y0),
                format_real_f32(bbox_1000.x1),
                format_real_f32(bbox_1000.y1),
            ),
            list,
        ),
        GlyphDrawing::Colored(list) => (format!("{} 0 d0\n", format_real_f32(width_1000)), list),
    };
    let seeded = std::mem::take(type3_resources);
    let device = PageDevice::new_type3(
        target,
        resources,
        &mut local_fonts,
        structure,
        page_ref,
        seeded,
    );
    let (content, updated_resources) = device.render_type3_list(list)?;
    *type3_resources = updated_resources;
    local_fonts.finish(target, None, &mut resources.conformance)?;
    let mut bytes = prefix.into_bytes();
    bytes.extend_from_slice(&content);
    Ok(bytes)
}

fn effective_bbox(
    area: Rect,
    area_to_stream: Matrix,
    page_bounds: Rect,
    page_to_stream: Matrix,
) -> Rect {
    if area.is_valid() && !area.is_infinite() {
        let mapped = area_to_stream.transform_rect(area);
        if mapped.is_valid() && !mapped.is_infinite() && !mapped.is_empty() {
            return mapped;
        }
    }
    page_to_stream.transform_rect(page_bounds)
}

pub(super) fn emit_cm(out: &mut Vec<u8>, m: Matrix) {
    let _ = writeln!(
        out,
        "{} {} {} {} {} {} cm",
        format_real_f32(m.a),
        format_real_f32(m.b),
        format_real_f32(m.c),
        format_real_f32(m.d),
        format_real_f32(m.e),
        format_real_f32(m.f),
    );
}

pub(super) fn emit_tm(out: &mut Vec<u8>, m: Matrix) {
    let _ = writeln!(
        out,
        "{} {} {} {} {} {} Tm",
        format_real_f32(m.a),
        format_real_f32(m.b),
        format_real_f32(m.c),
        format_real_f32(m.d),
        format_real_f32(m.e),
        format_real_f32(m.f),
    );
}

/// Emits a path cleanly, compressing single axis-aligned rectangles into PDF `re`.
pub(super) fn emit_path(out: &mut Vec<u8>, path: &Path) {
    if let Some(rect) = as_simple_rect(path) {
        let _ = writeln!(
            out,
            "{} {} {} {} re",
            format_real_f32(rect.x0),
            format_real_f32(rect.y0),
            format_real_f32(rect.width()),
            format_real_f32(rect.height()),
        );
        return;
    }
    for segment in path.segments() {
        match *segment {
            PathSegment::MoveTo(p) => {
                let _ = writeln!(out, "{} {} m", format_real_f32(p.x), format_real_f32(p.y));
            }
            PathSegment::LineTo(p) => {
                let _ = writeln!(out, "{} {} l", format_real_f32(p.x), format_real_f32(p.y));
            }
            PathSegment::CurveTo(c1, c2, end) => {
                let _ = writeln!(
                    out,
                    "{} {} {} {} {} {} c",
                    format_real_f32(c1.x),
                    format_real_f32(c1.y),
                    format_real_f32(c2.x),
                    format_real_f32(c2.y),
                    format_real_f32(end.x),
                    format_real_f32(end.y),
                );
            }
            PathSegment::Close => out.extend_from_slice(b"h\n"),
        }
    }
}

fn as_simple_rect(path: &Path) -> Option<Rect> {
    let [
        PathSegment::MoveTo(p0),
        PathSegment::LineTo(p1),
        PathSegment::LineTo(p2),
        PathSegment::LineTo(p3),
        PathSegment::Close,
    ] = path.segments()
    else {
        return None;
    };
    let horiz_first = (p0.y - p1.y).abs() < 1e-5
        && (p1.x - p2.x).abs() < 1e-5
        && (p2.y - p3.y).abs() < 1e-5
        && (p3.x - p0.x).abs() < 1e-5;
    let vert_first = (p0.x - p1.x).abs() < 1e-5
        && (p1.y - p2.y).abs() < 1e-5
        && (p2.x - p3.x).abs() < 1e-5
        && (p3.y - p0.y).abs() < 1e-5;
    (horiz_first || vert_first).then(|| Rect::new(p0.x, p0.y, p2.x, p2.y))
}

fn resolve_glyph_color(color: GlyphColor, foreground: &Paint) -> ([f32; 3], f32) {
    match color {
        GlyphColor::Fixed(rgba) => (
            [
                f32::from(rgba.r) / 255.0,
                f32::from(rgba.g) / 255.0,
                f32::from(rgba.b) / 255.0,
            ],
            f32::from(rgba.a) / 255.0,
        ),
        GlyphColor::Foreground { alpha } => {
            let rgb = match foreground.space.kind() {
                ColorSpaceKind::Gray => {
                    let g = foreground.components.first().copied().unwrap_or(0.0);
                    [g, g, g]
                }
                ColorSpaceKind::Rgb => [
                    foreground.components.first().copied().unwrap_or(0.0),
                    foreground.components.get(1).copied().unwrap_or(0.0),
                    foreground.components.get(2).copied().unwrap_or(0.0),
                ],
                ColorSpaceKind::Bgr => [
                    foreground.components.get(2).copied().unwrap_or(0.0),
                    foreground.components.get(1).copied().unwrap_or(0.0),
                    foreground.components.first().copied().unwrap_or(0.0),
                ],
                _ => {
                    let mut rgb = [0.0_f32; 3];
                    if let Ok(conv) = Converter::new(
                        &foreground.space,
                        &ColorSpace::device_rgb(),
                        foreground.params,
                    ) {
                        conv.convert(&foreground.components, &mut rgb);
                    }
                    rgb
                }
            };
            (rgb, (foreground.alpha * alpha).clamp(0.0, 1.0))
        }
    }
}

fn resolve_stops(stops: &[GradientStop], foreground: &Paint) -> Vec<(f32, [f32; 3])> {
    let mut resolved: Vec<(f32, [f32; 3])> = stops
        .iter()
        .map(|s| (s.offset, resolve_glyph_color(s.color, foreground).0))
        .collect();
    resolved.sort_by(|a, b| a.0.total_cmp(&b.0));
    resolved
}

fn eval_stops(stops: &[(f32, [f32; 3])], extend: GradientExtend, t: f32) -> [f32; 3] {
    if stops.is_empty() {
        return [0.0; 3];
    }
    if stops.len() == 1 {
        return stops[0].1;
    }
    let t = match extend {
        GradientExtend::Pad => t.clamp(0.0, 1.0),
        GradientExtend::Repeat => t.rem_euclid(1.0),
        GradientExtend::Reflect => {
            let u = t.rem_euclid(2.0);
            if u <= 1.0 { u } else { 2.0 - u }
        }
    };
    if t <= stops[0].0 {
        return stops[0].1;
    }
    for pair in stops.windows(2) {
        let (t0, c0) = pair[0];
        let (t1, c1) = pair[1];
        if t <= t1 {
            let span = t1 - t0;
            let u = if span.abs() > 1e-6 {
                ((t - t0) / span).clamp(0.0, 1.0)
            } else {
                0.0
            };
            return [
                c0[0] + (c1[0] - c0[0]) * u,
                c0[1] + (c1[1] - c0[1]) * u,
                c0[2] + (c1[2] - c0[2]) * u,
            ];
        }
    }
    stops[stops.len() - 1].1
}

struct StopsFunction {
    stops: Vec<(f32, [f32; 3])>,
    extend: GradientExtend,
}

impl ColorFunction for StopsFunction {
    fn eval(&self, input: &[f32], output: &mut [f32]) {
        let rgb = eval_stops(
            &self.stops,
            self.extend,
            input.first().copied().unwrap_or(0.0),
        );
        for (dst, src) in output.iter_mut().zip(rgb) {
            *dst = src;
        }
    }
}

struct SweepFunction {
    center: Point,
    start_angle: f32,
    end_angle: f32,
    stops: Vec<(f32, [f32; 3])>,
    extend: GradientExtend,
}

impl ColorFunction for SweepFunction {
    fn eval(&self, input: &[f32], output: &mut [f32]) {
        let x = input.first().copied().unwrap_or(0.0) - self.center.x;
        let y = input.get(1).copied().unwrap_or(0.0) - self.center.y;
        // COLR sweep angles are clockwise from +x with y up.
        let angle = (-y).atan2(x).to_degrees().rem_euclid(360.0);
        let span = self.end_angle - self.start_angle;
        let t = if span.abs() > 1e-6 {
            (angle - self.start_angle) / span
        } else {
            0.0
        };
        let rgb = eval_stops(&self.stops, self.extend, t);
        for (dst, src) in output.iter_mut().zip(rgb) {
            *dst = src;
        }
    }
}

fn composite_to_blend(mode: CompositeMode) -> BlendMode {
    match mode {
        CompositeMode::Multiply => BlendMode::Multiply,
        CompositeMode::Screen => BlendMode::Screen,
        CompositeMode::Overlay => BlendMode::Overlay,
        CompositeMode::Darken => BlendMode::Darken,
        CompositeMode::Lighten => BlendMode::Lighten,
        CompositeMode::ColorDodge => BlendMode::ColorDodge,
        CompositeMode::ColorBurn => BlendMode::ColorBurn,
        CompositeMode::HardLight => BlendMode::HardLight,
        CompositeMode::SoftLight => BlendMode::SoftLight,
        CompositeMode::Difference => BlendMode::Difference,
        CompositeMode::Exclusion => BlendMode::Exclusion,
        CompositeMode::Hue => BlendMode::Hue,
        CompositeMode::Saturation => BlendMode::Saturation,
        CompositeMode::Color => BlendMode::Color,
        CompositeMode::Luminosity => BlendMode::Luminosity,
        _ => BlendMode::Normal,
    }
}
