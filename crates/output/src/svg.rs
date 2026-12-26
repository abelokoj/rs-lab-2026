//! Scalable Vector Graphics (SVG) output.
//!
//! Emits text either as selectable `<text>` elements with embedded subset OpenType fonts or as
//! reusable `<path>` outlines, reuses images and patterns in `<defs>`, translates linear and
//! nested radial shadings to native SVG gradients (rasterizing meshes, functions, and cones), and
//! preserves clips, soft masks, transparency groups, blend modes, layers, and links.

mod shading;
mod text;

use std::collections::HashMap;
use std::fmt::Write as _;
use std::io::Write;
use std::sync::Arc;

use rupdf_codec::crypto::sha256;
use rupdf_color::{ColorParams, ColorSpace, ConverterCache, DefaultColorSpaces};
use rupdf_core::number::format_real_f32 as num;
use rupdf_core::options::Options;
use rupdf_core::xml::{escape_attribute, escape_text};
use rupdf_core::{Matrix, Path, PathSegment, Point, Rect};
use rupdf_display::{
    Backdrop, BlendMode, Device, DeviceError, DisplayList, Event, FillRule, Group, Interpolation,
    LineCap, LineJoin, Link, LinkTarget, Mask, MaskKind, Paint, ReplayOptions, StrokeStyle, Tile,
};

use self::text::{FontCollector, TextPaint};
use crate::error::invalid;
use crate::pages::{Context, DocumentInfo, PageExtras, PageWriter, remap_page};
use crate::params::take_choice;
use crate::picture::{self, Picture};
use crate::sink::{PageFiles, Repeat};
use crate::{OutputError, OutputFormat, Sink};

/// Color converter cache budget per SVG writer.
const CONVERTER_CACHE_BYTES: usize = 8 << 20;
/// Maximum nested pattern tiles.
const MAX_TILE_DEPTH: usize = 16;
/// Maximum neighbor repetitions when pattern cells overlap.
const MAX_TILE_OVERLAP: u32 = 16;
/// Transfer function sample count for SVG `<feComponentTransfer>` tables.
const TRANSFER_SAMPLES: usize = 65;

/// How text is written into SVG.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum TextMode {
    /// `<text>` elements with embedded subset fonts (or system fonts when `embed-fonts=no`).
    Text,
    /// `<path>` outlines, reused via `<defs>`/`<use>`.
    Path,
}

#[derive(Debug, Clone, Copy)]
pub(super) struct SvgOptions {
    pub(super) text_mode: TextMode,
    pub(super) embed_fonts: bool,
    pub(super) reuse_images: bool,
    pub(super) reuse_glyphs: bool,
    pub(super) resolution: f32,
    pub(super) page_gap: f32,
}

/// Identifies a reusable pattern cell in pattern space.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct PatternKey {
    id: u64,
    cell: [u32; 4],
    x_step: u32,
    y_step: u32,
}

impl PatternKey {
    fn from_tile(tile: &Tile) -> Option<Self> {
        (tile.id != 0).then(|| Self {
            id: tile.id,
            cell: [tile.cell.x0, tile.cell.y0, tile.cell.x1, tile.cell.y1].map(f32::to_bits),
            x_step: tile.x_step.to_bits(),
            y_step: tile.y_step.to_bits(),
        })
    }
}

/// An open `<g>` wrapper on the SVG scope stack.
#[derive(Debug, Clone)]
enum Scope {
    Clip { open_tag: String },
    Group,
    Layer { open_tag: String },
}

/// Captured state while inside `BeginMask` or `BeginTile`.
enum Capture {
    Mask {
        mask: Arc<Mask>,
        parent_body: String,
        parent_scopes: Vec<Scope>,
        parent_clips: Vec<Rect>,
    },
    Tile {
        tile: Arc<Tile>,
        events: Vec<Event>,
        nesting: usize,
    },
}

/// Builds the `<defs>` and body markup for one SVG page or one combined multi-page SVG.
pub(super) struct SvgBuilder {
    pub(super) options: SvgOptions,
    pub(super) context: Context,
    pub(super) defaults: DefaultColorSpaces,
    pub(super) converters: ConverterCache,
    fonts: FontCollector,
    pub(super) glyph_ids: HashMap<(u64, u32), String>,
    pub(super) paint_override: Option<Paint>,
    pub(super) program_depth: usize,
    pub(super) page_bounds: Rect,
    defs: Vec<String>,
    body: String,
    next_id: usize,
    image_ids: HashMap<[u8; 32], String>,
    pattern_ids: HashMap<PatternKey, String>,
    scopes: Vec<Scope>,
    clip_bounds: Vec<Rect>,
    captures: Vec<Capture>,
    tile_depth: usize,
}

impl SvgBuilder {
    fn new(options: SvgOptions, context: Context) -> Self {
        Self {
            options,
            context,
            defaults: DefaultColorSpaces::default(),
            converters: ConverterCache::new(CONVERTER_CACHE_BYTES),
            fonts: FontCollector::default(),
            glyph_ids: HashMap::new(),
            paint_override: None,
            program_depth: 0,
            page_bounds: Rect::default(),
            defs: Vec::new(),
            body: String::new(),
            next_id: 0,
            image_ids: HashMap::new(),
            pattern_ids: HashMap::new(),
            scopes: Vec::new(),
            clip_bounds: Vec::new(),
            captures: Vec::new(),
            tile_depth: 0,
        }
    }

    /// Resets per-page state while keeping document-wide `<defs>` if `keep_shared` is true.
    fn start_page(&mut self, bounds: Rect, keep_shared: bool) {
        self.page_bounds = bounds;
        self.body.clear();
        self.scopes.clear();
        self.clip_bounds.clear();
        self.captures.clear();
        self.defaults = DefaultColorSpaces::default();
        self.paint_override = None;
        self.program_depth = 0;
        self.tile_depth = 0;
        if !keep_shared {
            self.defs.clear();
            self.next_id = 0;
            self.image_ids.clear();
            self.glyph_ids.clear();
            self.pattern_ids.clear();
            self.fonts.clear();
        }
    }

    pub(super) fn alloc_id(&mut self, prefix: &str) -> String {
        self.next_id += 1;
        format!("{prefix}{}", self.next_id)
    }

    pub(super) fn push_def(&mut self, def: String) {
        self.defs.push(def);
    }

    pub(super) fn push_body(&mut self, fragment: &str) {
        self.body.push_str(fragment);
    }

    pub(super) fn visible_bounds(&self) -> Rect {
        self.clip_bounds.last().copied().unwrap_or(self.page_bounds)
    }

    pub(super) fn color_rgb(
        &self,
        space: &ColorSpace,
        components: &[f32],
        params: ColorParams,
    ) -> [u8; 3] {
        let resolved = self.defaults.resolve(space);
        let mut rgb = [0.0; 3];
        if let Ok(converter) =
            self.converters
                .converter(&resolved, &ColorSpace::device_rgb(), params)
        {
            converter.convert(components, &mut rgb);
        }
        rgb.map(|c| (c.clamp(0.0, 1.0) * 255.0).round() as u8)
    }

    pub(super) fn color_hex(
        &self,
        space: &ColorSpace,
        components: &[f32],
        params: ColorParams,
    ) -> String {
        hex_rgb(self.color_rgb(space, components, params))
    }

    pub(super) fn stroke_attrs(&self, style: &StrokeStyle, color: &str, alpha: f32) -> String {
        let mut attrs = format!(" stroke=\"{color}\"");
        if alpha < 1.0 {
            let _ = write!(attrs, " stroke-opacity=\"{}\"", num(alpha.clamp(0.0, 1.0)));
        }
        if style.width <= 0.0 {
            attrs.push_str(" stroke-width=\"1\" vector-effect=\"non-scaling-stroke\"");
        } else {
            let _ = write!(attrs, " stroke-width=\"{}\"", num(style.width));
        }
        let cap = match style.start_cap {
            LineCap::Butt | LineCap::Triangle => "butt",
            LineCap::Round => "round",
            LineCap::Square => "square",
        };
        if cap != "butt" {
            let _ = write!(attrs, " stroke-linecap=\"{cap}\"");
        }
        let join = match style.join {
            LineJoin::Miter => "miter",
            LineJoin::Round => "round",
            LineJoin::Bevel => "bevel",
            LineJoin::MiterClip => "miter-clip",
        };
        if join != "miter" {
            let _ = write!(attrs, " stroke-linejoin=\"{join}\"");
        }
        if matches!(style.join, LineJoin::Miter | LineJoin::MiterClip)
            && (style.miter_limit - 4.0).abs() > 1e-4
        {
            let _ = write!(attrs, " stroke-miterlimit=\"{}\"", num(style.miter_limit));
        }
        if !style.dashes.is_empty() {
            let dashes: Vec<String> = style.dashes.iter().map(|&d| num(d)).collect();
            let _ = write!(attrs, " stroke-dasharray=\"{}\"", dashes.join(" "));
            if style.dash_phase != 0.0 {
                let _ = write!(attrs, " stroke-dashoffset=\"{}\"", num(style.dash_phase));
            }
        }
        attrs
    }

    /// Writes an image positioned by `rect` in page space (top row at `rect.y0`).
    pub(super) fn write_image_rect(
        &mut self,
        picture: &Picture,
        rect: Rect,
        alpha: f32,
        nearest: bool,
    ) {
        let transform = Matrix::new(rect.width(), 0.0, 0.0, rect.height(), rect.x0, rect.y0);
        self.emit_unit_image(picture, transform, alpha, nearest);
    }

    /// Writes an image whose unit square has its top row at y = 1 (PDF / display-list convention).
    pub(super) fn write_image_matrix(
        &mut self,
        picture: &Picture,
        transform: Matrix,
        alpha: f32,
        nearest: bool,
    ) {
        let flip = Matrix::new(1.0, 0.0, 0.0, -1.0, 0.0, 1.0);
        self.emit_unit_image(picture, flip.concat(transform), alpha, nearest);
    }

    fn emit_unit_image(&mut self, picture: &Picture, transform: Matrix, alpha: f32, nearest: bool) {
        if alpha <= 0.0 {
            return;
        }
        let rendering = if nearest {
            " image-rendering=\"pixelated\""
        } else {
            ""
        };
        let opacity = if alpha < 1.0 {
            format!(" opacity=\"{}\"", num(alpha.clamp(0.0, 1.0)))
        } else {
            String::new()
        };
        if self.options.reuse_images {
            let def_id = self.intern_image(picture);
            let line = format!(
                "<use href=\"#{def_id}\"{opacity}{rendering}{}/>\n",
                matrix_attr(transform)
            );
            self.push_body(&line);
        } else {
            let uri = format!(
                "data:{};base64,{}",
                picture.media_type(),
                base64(&picture.data)
            );
            let line = format!(
                "<image width=\"1\" height=\"1\" preserveAspectRatio=\"none\" \
                 href=\"{uri}\"{opacity}{rendering}{}/>\n",
                matrix_attr(transform),
            );
            self.push_body(&line);
        }
    }

    fn intern_image(&mut self, picture: &Picture) -> String {
        let digest = sha256(&picture.data);
        if let Some(id) = self.image_ids.get(&digest) {
            return id.clone();
        }
        let id = self.alloc_id("i");
        let uri = format!(
            "data:{};base64,{}",
            picture.media_type(),
            base64(&picture.data)
        );
        self.push_def(format!(
            "<image id=\"{id}\" width=\"1\" height=\"1\" preserveAspectRatio=\"none\" \
             href=\"{uri}\"/>"
        ));
        self.image_ids.insert(digest, id.clone());
        id
    }

    pub(super) fn push_clip_scope(&mut self, open_tag: String, bounds: Option<Rect>) {
        self.push_body(&open_tag);
        self.scopes.push(Scope::Clip { open_tag });
        let current = self.visible_bounds();
        let next = bounds.map_or(current, |rect| current.intersect(rect));
        self.clip_bounds.push(next);
    }

    fn pop_clip_scope(&mut self) {
        let mut reopened = Vec::new();
        while let Some(scope) = self.scopes.pop() {
            match scope {
                Scope::Clip { .. } => {
                    self.push_body("</g>\n");
                    self.clip_bounds.pop();
                    break;
                }
                Scope::Layer { .. } => {
                    self.push_body("</g>\n");
                    reopened.push(scope);
                }
                Scope::Group => {
                    // Groups are balanced with clips in DisplayList, so put back if unexpected.
                    self.scopes.push(scope);
                    break;
                }
            }
        }
        for scope in reopened.into_iter().rev() {
            if let Scope::Layer { open_tag } = &scope {
                self.push_body(open_tag);
            }
            self.scopes.push(scope);
        }
    }

    fn pop_group_scope(&mut self) {
        let mut reopened = Vec::new();
        while let Some(scope) = self.scopes.pop() {
            self.push_body("</g>\n");
            match scope {
                Scope::Group => {
                    self.clip_bounds.pop();
                    break;
                }
                Scope::Layer { .. } => reopened.push(scope),
                Scope::Clip { .. } => {
                    self.clip_bounds.pop();
                }
            }
        }
        for scope in reopened.into_iter().rev() {
            if let Scope::Layer { open_tag } = &scope {
                self.push_body(open_tag);
            }
            self.scopes.push(scope);
        }
    }

    fn push_layer(&mut self, name: &str) {
        let open_tag = format!("<g data-layer=\"{}\">\n", escape_attribute(name));
        self.push_body(&open_tag);
        self.scopes.push(Scope::Layer { open_tag });
    }

    fn pop_layer(&mut self) {
        // Close and later reopen any overlapping Clip scopes without splitting Groups.
        let mut reopened = Vec::new();
        while let Some(scope) = self.scopes.pop() {
            match scope {
                Scope::Layer { .. } => {
                    self.push_body("</g>\n");
                    break;
                }
                Scope::Clip { .. } => {
                    self.push_body("</g>\n");
                    reopened.push(scope);
                }
                Scope::Group => {
                    // Do not split a transparency group; put it back and restore clips.
                    self.scopes.push(scope);
                    break;
                }
            }
        }
        for scope in reopened.into_iter().rev() {
            if let Scope::Clip { open_tag } = &scope {
                self.push_body(open_tag);
            }
            self.scopes.push(scope);
        }
    }

    fn close_all_scopes(&mut self) {
        while self.scopes.pop().is_some() {
            self.push_body("</g>\n");
        }
        self.clip_bounds.clear();
    }

    pub(super) fn replay_nested(
        &mut self,
        list: &DisplayList,
        transform: Matrix,
        paint_override: Option<Paint>,
    ) -> Result<(), DeviceError> {
        let saved_override = std::mem::replace(&mut self.paint_override, paint_override);
        let replay = ReplayOptions {
            transform,
            area: None,
            cancel: self.context.cancel.clone(),
        };
        let result = list.replay(self, &replay);
        self.paint_override = saved_override;
        result
    }

    fn begin_mask(&mut self, mask: Arc<Mask>) {
        let parent_body = std::mem::take(&mut self.body);
        let parent_scopes = std::mem::take(&mut self.scopes);
        let parent_clips = std::mem::take(&mut self.clip_bounds);
        let mask_rect = self.mask_rect(&mask);
        self.clip_bounds.push(mask_rect);
        if let MaskKind::Luminosity(Some(Backdrop { space, components })) = &mask.kind {
            let color = self.color_hex(space, components, ColorParams::default());
            self.push_body(&format!(
                "<rect x=\"{}\" y=\"{}\" width=\"{}\" height=\"{}\" fill=\"{color}\"/>\n",
                num(mask_rect.x0),
                num(mask_rect.y0),
                num(mask_rect.width()),
                num(mask_rect.height()),
            ));
        }
        self.captures.push(Capture::Mask {
            mask,
            parent_body,
            parent_scopes,
            parent_clips,
        });
    }

    fn end_mask(&mut self) {
        self.close_all_scopes();
        let Some(Capture::Mask {
            mask,
            parent_body,
            parent_scopes,
            parent_clips,
        }) = self.captures.pop()
        else {
            return;
        };
        let mask_content = std::mem::replace(&mut self.body, parent_body);
        self.scopes = parent_scopes;
        self.clip_bounds = parent_clips;

        let mask_rect = self.mask_rect(&mask);
        let mask_id = self.alloc_id("m");
        let mask_type = match mask.kind {
            MaskKind::Alpha => "alpha",
            MaskKind::Luminosity(_) => "luminance",
        };
        let filter_attr = if let Some(transfer) = &mask.transfer {
            let filter_id = self.alloc_id("flt");
            let values: Vec<String> = (0..TRANSFER_SAMPLES)
                .map(|index| {
                    let t = index as f32 / (TRANSFER_SAMPLES - 1) as f32;
                    let mut out = [0.0];
                    transfer.eval(&[t], &mut out);
                    num(out[0].clamp(0.0, 1.0))
                })
                .collect();
            let table = values.join(" ");
            let transfer_xml = match mask.kind {
                MaskKind::Alpha => format!(
                    "<filter id=\"{filter_id}\"><feComponentTransfer>\
                     <feFuncA type=\"table\" tableValues=\"{table}\"/>\
                     </feComponentTransfer></filter>"
                ),
                MaskKind::Luminosity(_) => format!(
                    "<filter id=\"{filter_id}\"><feComponentTransfer>\
                     <feFuncR type=\"table\" tableValues=\"{table}\"/>\
                     <feFuncG type=\"table\" tableValues=\"{table}\"/>\
                     <feFuncB type=\"table\" tableValues=\"{table}\"/>\
                     </feComponentTransfer></filter>"
                ),
            };
            self.push_def(transfer_xml);
            format!(" filter=\"url(#{filter_id})\"")
        } else {
            String::new()
        };
        let wrapped = if filter_attr.is_empty() {
            mask_content
        } else {
            format!("<g{filter_attr}>\n{mask_content}</g>\n")
        };
        self.push_def(format!(
            "<mask id=\"{mask_id}\" maskUnits=\"userSpaceOnUse\" x=\"{}\" y=\"{}\" \
             width=\"{}\" height=\"{}\" mask-type=\"{mask_type}\" \
             style=\"mask-type:{mask_type}\">\n{wrapped}</mask>",
            num(mask_rect.x0),
            num(mask_rect.y0),
            num(mask_rect.width()),
            num(mask_rect.height()),
        ));
        self.push_clip_scope(format!("<g mask=\"url(#{mask_id})\">\n"), Some(mask_rect));
    }

    fn mask_rect(&self, mask: &Mask) -> Rect {
        if mask.area.is_infinite() {
            return self.page_bounds;
        }
        let transformed = mask.transform.transform_rect(mask.area);
        if transformed.is_infinite() || !transformed.is_valid() {
            self.page_bounds
        } else {
            transformed
        }
    }

    fn finish_tile(&mut self, tile: Arc<Tile>, events: Vec<Event>) -> Result<(), DeviceError> {
        let Some(inverse) = tile.transform.invert() else {
            return Ok(());
        };
        let cell_w = tile.cell.width();
        let cell_h = tile.cell.height();
        if !(cell_w > 0.0 && cell_h > 0.0 && cell_w.is_finite() && cell_h.is_finite()) {
            return Ok(());
        }
        let step_x = if tile.x_step.abs() > 0.0 && tile.x_step.is_finite() {
            tile.x_step.abs()
        } else {
            cell_w
        };
        let step_y = if tile.y_step.abs() > 0.0 && tile.y_step.is_finite() {
            tile.y_step.abs()
        } else {
            cell_h
        };

        let pattern_id = if let Some(key) = PatternKey::from_tile(&tile)
            && let Some(existing) = self.pattern_ids.get(&key)
        {
            existing.clone()
        } else {
            if self.tile_depth >= MAX_TILE_DEPTH {
                self.context
                    .diagnostics
                    .warn("pattern left out: patterns are nested too deeply");
                return Ok(());
            }
            let parent_body = std::mem::take(&mut self.body);
            let parent_scopes = std::mem::take(&mut self.scopes);
            let parent_clips = std::mem::take(&mut self.clip_bounds);
            let parent_bounds = std::mem::replace(&mut self.page_bounds, tile.cell);
            self.tile_depth += 1;

            let mut cell_result = Ok(());
            for event in &events {
                if let Err(err) = self.event(&event.transformed(inverse)) {
                    cell_result = Err(err);
                    break;
                }
            }
            self.close_all_scopes();
            self.tile_depth -= 1;
            let cell_body = std::mem::replace(&mut self.body, parent_body);
            self.scopes = parent_scopes;
            self.clip_bounds = parent_clips;
            self.page_bounds = parent_bounds;
            cell_result?;

            let cell_clip_id = self.alloc_id("c");
            self.push_def(format!(
                "<clipPath id=\"{cell_clip_id}\"><rect x=\"{}\" y=\"{}\" width=\"{}\" \
                 height=\"{}\"/></clipPath>",
                num(tile.cell.x0),
                num(tile.cell.y0),
                num(cell_w),
                num(cell_h),
            ));
            let clipped_cell = format!("<g clip-path=\"url(#{cell_clip_id})\">\n{cell_body}</g>");

            let overlap_x =
                ((cell_w / step_x - 1e-4).ceil().max(1.0) as u32 - 1).min(MAX_TILE_OVERLAP);
            let overlap_y =
                ((cell_h / step_y - 1e-4).ceil().max(1.0) as u32 - 1).min(MAX_TILE_OVERLAP);
            let pattern_body = if overlap_x == 0 && overlap_y == 0 {
                clipped_cell
            } else {
                let cell_id = self.alloc_id("pc");
                self.push_def(format!("<g id=\"{cell_id}\">\n{clipped_cell}\n</g>"));
                let mut repeated = String::new();
                for row in (0..=overlap_y).rev() {
                    for col in (0..=overlap_x).rev() {
                        let dx = -(col as f32) * step_x;
                        let dy = -(row as f32) * step_y;
                        let _ = writeln!(
                            repeated,
                            "<use href=\"#{cell_id}\"{}/>",
                            matrix_attr(Matrix::translate(dx, dy))
                        );
                    }
                }
                repeated
            };

            let id = self.alloc_id("p");
            self.push_def(format!(
                "<pattern id=\"{id}\" patternUnits=\"userSpaceOnUse\" x=\"{}\" y=\"{}\" \
                 width=\"{}\" height=\"{}\">\n{pattern_body}\n</pattern>",
                num(tile.cell.x0),
                num(tile.cell.y0),
                num(step_x),
                num(step_y),
            ));
            if let Some(key) = PatternKey::from_tile(&tile) {
                self.pattern_ids.insert(key, id.clone());
            }
            id
        };

        let fill_area = if tile.area.is_infinite() {
            inverse.transform_rect(self.visible_bounds())
        } else {
            tile.area
        };
        if !fill_area.is_empty() && fill_area.is_valid() {
            let line = format!(
                "<rect x=\"{}\" y=\"{}\" width=\"{}\" height=\"{}\" fill=\"url(#{pattern_id})\"{}/>\n",
                num(fill_area.x0),
                num(fill_area.y0),
                num(fill_area.width()),
                num(fill_area.height()),
                matrix_attr(tile.transform),
            );
            self.push_body(&line);
        }
        Ok(())
    }

    fn write_links(&mut self, links: &[Link], resolve: impl Fn(usize) -> Option<String>) {
        let page_map: Option<Vec<usize>> = self.context.page_map().map(<[usize]>::to_vec);
        for link in links {
            let Some(href) = resolve_link_href(&link.target, page_map.as_deref(), &resolve) else {
                continue;
            };
            let title = link
                .description
                .as_deref()
                .filter(|d| !d.is_empty())
                .map(|d| format!("<title>{}</title>", escape_text(d)))
                .unwrap_or_default();
            for quad in &link.areas {
                if quad.is_empty() {
                    continue;
                }
                let shape = format!(
                    "<polygon points=\"{},{} {},{} {},{} {},{}\" fill=\"transparent\" \
                     stroke=\"none\"/>",
                    num(quad.ul.x),
                    num(quad.ul.y),
                    num(quad.ur.x),
                    num(quad.ur.y),
                    num(quad.lr.x),
                    num(quad.lr.y),
                    num(quad.ll.x),
                    num(quad.ll.y),
                );
                let line = format!(
                    "<a href=\"{}\">{title}{shape}</a>\n",
                    escape_attribute(&href)
                );
                self.push_body(&line);
            }
        }
    }

    fn format_defs(&self) -> String {
        let css = self.fonts.css();
        if self.defs.is_empty() && css.is_empty() {
            return String::new();
        }
        let mut out = String::from("<defs>\n");
        if !css.is_empty() {
            out.push_str("<style type=\"text/css\">\n");
            out.push_str(&css);
            out.push_str("</style>\n");
        }
        for def in &self.defs {
            out.push_str(def);
            out.push('\n');
        }
        out.push_str("</defs>\n");
        out
    }
}

impl Device for SvgBuilder {
    fn event(&mut self, event: &Event) -> Result<(), DeviceError> {
        // When recording a pattern cell, buffer every event until its matching EndTile.
        if let Some(Capture::Tile {
            nesting, events, ..
        }) = self.captures.last_mut()
        {
            match event {
                Event::BeginTile(_) => {
                    *nesting += 1;
                    events.push(event.clone());
                    return Ok(());
                }
                Event::EndTile if *nesting > 0 => {
                    *nesting -= 1;
                    events.push(event.clone());
                    return Ok(());
                }
                Event::EndTile => {
                    if let Some(Capture::Tile { tile, events, .. }) = self.captures.pop() {
                        return self.finish_tile(tile, events);
                    }
                    return Ok(());
                }
                _ => {
                    events.push(event.clone());
                    return Ok(());
                }
            }
        }

        match event {
            Event::FillPath {
                path,
                rule,
                transform,
                paint,
            } => {
                let effective = self.paint_override.as_ref().unwrap_or(paint);
                if path.is_empty() || effective.alpha <= 0.0 {
                    return Ok(());
                }
                let color =
                    self.color_hex(&effective.space, &effective.components, effective.params);
                let mut line = format!("<path d=\"{}\" fill=\"{color}\"", path_data(path));
                if effective.alpha < 1.0 {
                    let _ = write!(
                        line,
                        " fill-opacity=\"{}\"",
                        num(effective.alpha.clamp(0.0, 1.0))
                    );
                }
                if *rule == FillRule::EvenOdd {
                    line.push_str(" fill-rule=\"evenodd\"");
                }
                line.push_str(&matrix_attr(*transform));
                line.push_str("/>\n");
                self.push_body(&line);
            }
            Event::StrokePath {
                path,
                style,
                transform,
                paint,
            } => {
                let effective = self.paint_override.as_ref().unwrap_or(paint);
                if path.is_empty() || effective.alpha <= 0.0 {
                    return Ok(());
                }
                let color =
                    self.color_hex(&effective.space, &effective.components, effective.params);
                let attrs = self.stroke_attrs(style, &color, effective.alpha);
                let line = format!(
                    "<path d=\"{}\" fill=\"none\"{attrs}{}/>\n",
                    path_data(path),
                    matrix_attr(*transform),
                );
                self.push_body(&line);
            }
            Event::ClipPath {
                path,
                rule,
                transform,
            } => {
                let id = self.alloc_id("c");
                let clip_rule = if *rule == FillRule::EvenOdd {
                    " clip-rule=\"evenodd\""
                } else {
                    ""
                };
                self.push_def(format!(
                    "<clipPath id=\"{id}\"><path d=\"{}\"{clip_rule}{}/></clipPath>",
                    path_data(path),
                    matrix_attr(*transform),
                ));
                let bounds = transform.transform_rect(path.bounds());
                self.push_clip_scope(format!("<g clip-path=\"url(#{id})\">\n"), Some(bounds));
            }
            Event::ClipStrokePath {
                path,
                style,
                transform,
            } => {
                let id = self.alloc_id("m");
                let bounds = self.page_bounds;
                let attrs = self.stroke_attrs(style, "#ffffff", 1.0);
                self.push_def(format!(
                    "<mask id=\"{id}\" maskUnits=\"userSpaceOnUse\" x=\"{}\" y=\"{}\" \
                     width=\"{}\" height=\"{}\" mask-type=\"luminance\" \
                     style=\"mask-type:luminance\">\n\
                     <path d=\"{}\" fill=\"none\"{attrs}{}/>\n</mask>",
                    num(bounds.x0),
                    num(bounds.y0),
                    num(bounds.width()),
                    num(bounds.height()),
                    path_data(path),
                    matrix_attr(*transform),
                ));
                let clip_rect =
                    transform.transform_rect(path.bounds().inset(-style.reach(), -style.reach()));
                self.push_clip_scope(format!("<g mask=\"url(#{id})\">\n"), Some(clip_rect));
            }
            Event::FillText {
                text,
                transform,
                paint,
            } => self.draw_text(text, *transform, TextPaint::Fill(paint))?,
            Event::StrokeText {
                text,
                style,
                transform,
                paint,
            } => self.draw_text(text, *transform, TextPaint::Stroke(paint, style))?,
            Event::ClipText { text, transform } => self.clip_text(text, *transform, None),
            Event::ClipStrokeText {
                text,
                style,
                transform,
            } => self.clip_text(text, *transform, Some(style)),
            Event::IgnoreText { text, transform } => {
                self.draw_text(text, *transform, TextPaint::Ignore)?;
            }
            Event::FillShading {
                shading,
                transform,
                alpha,
                params,
            } => self
                .fill_shading(shading, *transform, *alpha, *params)
                .map_err(DeviceError::from)?,
            Event::FillImage {
                image,
                transform,
                alpha,
                ..
            } => {
                let picture =
                    picture::from_image(image, None, &self.context).map_err(DeviceError::from)?;
                self.write_image_matrix(
                    &picture,
                    *transform,
                    *alpha,
                    image.interpolation() == Interpolation::Nearest,
                );
            }
            Event::FillStencil {
                image,
                transform,
                paint,
            } => {
                let effective = self.paint_override.as_ref().unwrap_or(paint);
                if effective.alpha <= 0.0 {
                    return Ok(());
                }
                let solid = Paint {
                    alpha: 1.0,
                    ..effective.clone()
                };
                let picture = picture::from_image(image, Some(&solid), &self.context)
                    .map_err(DeviceError::from)?;
                self.write_image_matrix(
                    &picture,
                    *transform,
                    effective.alpha,
                    image.interpolation() == Interpolation::Nearest,
                );
            }
            Event::ClipStencil { image, transform } => {
                let white = Paint::gray(1.0);
                let picture = picture::from_image(image, Some(&white), &self.context)
                    .map_err(DeviceError::from)?;
                let id = self.alloc_id("m");
                let bounds = self.page_bounds;
                let flip = Matrix::new(1.0, 0.0, 0.0, -1.0, 0.0, 1.0);
                let img_uri = format!(
                    "data:{};base64,{}",
                    picture.media_type(),
                    base64(&picture.data)
                );
                self.push_def(format!(
                    "<mask id=\"{id}\" maskUnits=\"userSpaceOnUse\" x=\"{}\" y=\"{}\" \
                     width=\"{}\" height=\"{}\" mask-type=\"alpha\" style=\"mask-type:alpha\">\n\
                     <image width=\"1\" height=\"1\" preserveAspectRatio=\"none\" \
                     href=\"{img_uri}\"{}/>\n</mask>",
                    num(bounds.x0),
                    num(bounds.y0),
                    num(bounds.width()),
                    num(bounds.height()),
                    matrix_attr(flip.concat(*transform)),
                ));
                let clip_rect = transform.transform_rect(Rect::new(0.0, 0.0, 1.0, 1.0));
                self.push_clip_scope(format!("<g mask=\"url(#{id})\">\n"), Some(clip_rect));
            }
            Event::PopClip => self.pop_clip_scope(),
            Event::BeginMask(mask) => self.begin_mask(Arc::clone(mask)),
            Event::EndMask => self.end_mask(),
            Event::BeginGroup(group) => self.begin_group(group),
            Event::EndGroup => self.pop_group_scope(),
            Event::BeginTile(tile) => {
                self.captures.push(Capture::Tile {
                    tile: Arc::clone(tile),
                    events: Vec::new(),
                    nesting: 0,
                });
            }
            Event::EndTile => {}
            Event::SetDefaultColorSpaces(defaults) => {
                self.defaults = (**defaults).clone();
            }
            Event::BeginLayer(name) => self.push_layer(name),
            Event::EndLayer => self.pop_layer(),
            Event::SetHints(_)
            | Event::BeginStructure { .. }
            | Event::EndStructure
            | Event::BeginMetatext { .. }
            | Event::EndMetatext => {}
            _ => {}
        }
        Ok(())
    }
}

impl SvgBuilder {
    fn begin_group(&mut self, group: &Group) {
        let mut open = String::from("<g");
        if group.alpha < 1.0 {
            let _ = write!(open, " opacity=\"{}\"", num(group.alpha.clamp(0.0, 1.0)));
        }
        let mut styles = Vec::new();
        if group.blend_mode != BlendMode::Normal {
            styles.push(format!(
                "mix-blend-mode:{}",
                svg_blend_mode(group.blend_mode)
            ));
        }
        if group.isolated {
            styles.push("isolation:isolate".to_owned());
        }
        if !styles.is_empty() {
            let _ = write!(open, " style=\"{}\"", styles.join(";"));
        }
        let next_clip = if !group.area.is_infinite() && !group.area.is_empty() {
            let clip_id = self.alloc_id("c");
            self.push_def(format!(
                "<clipPath id=\"{clip_id}\"><rect x=\"{}\" y=\"{}\" width=\"{}\" \
                 height=\"{}\"{}/></clipPath>",
                num(group.area.x0),
                num(group.area.y0),
                num(group.area.width()),
                num(group.area.height()),
                matrix_attr(group.transform),
            ));
            let _ = write!(open, " clip-path=\"url(#{clip_id})\"");
            self.visible_bounds()
                .intersect(group.transform.transform_rect(group.area))
        } else {
            self.visible_bounds()
        };
        open.push_str(">\n");
        self.push_body(&open);
        self.scopes.push(Scope::Group);
        self.clip_bounds.push(next_clip);
    }
}

/// Output mode: one SVG per page, or one combined SVG document with all pages stacked vertically.
enum SvgTarget {
    PerPage {
        files: PageFiles,
    },
    SingleFile {
        out: Box<dyn Write + Send>,
        pages: Vec<RenderedPage>,
        total_bytes: usize,
    },
}

struct RenderedPage {
    number: usize,
    bounds: Rect,
    body: String,
}

struct SvgWriter {
    builder: SvgBuilder,
    target: SvgTarget,
    title: Option<String>,
    page_count: usize,
}

/// Starts an SVG writer.
pub(crate) fn writer(
    _format: OutputFormat,
    options: &mut Options,
    context: Context,
    sink: Sink,
) -> Result<Box<dyn PageWriter>, OutputError> {
    let text_choices = [("text", TextMode::Text), ("path", TextMode::Path)];
    let text_mode =
        take_choice(options, "text", &text_choices, "text or path")?.unwrap_or(TextMode::Text);
    let embed_fonts = options.take_bool("embed-fonts")?.unwrap_or(true);
    let no_reuse_images = options.take_bool("no-reuse-images")?.unwrap_or(false);
    let reuse_images = options
        .take_bool("reuse-images")?
        .unwrap_or(!no_reuse_images);
    let reuse_glyphs = options.take_bool("reuse-glyphs")?.unwrap_or(true);
    let resolution = match options.take_number("resolution")? {
        Some(value) if !(1.0..=100_000.0).contains(&value) => {
            return Err(invalid(
                "resolution",
                value.to_string(),
                "a number of pixels per inch from 1 to 100000",
            ));
        }
        Some(value) => value as f32,
        None => 150.0,
    };
    let page_gap = match options.take_number("page-gap")? {
        Some(value) if value < 0.0 => {
            return Err(invalid(
                "page-gap",
                value.to_string(),
                "a non-negative number",
            ));
        }
        Some(value) => value as f32,
        None => 0.0,
    };
    let single_file = options
        .take_bool("single-file")?
        .unwrap_or(!sink.has_files());

    let svg_options = SvgOptions {
        text_mode,
        embed_fonts,
        reuse_images,
        reuse_glyphs,
        resolution,
        page_gap,
    };
    let target = if single_file {
        SvgTarget::SingleFile {
            out: sink.into_single()?,
            pages: Vec::new(),
            total_bytes: 0,
        }
    } else {
        SvgTarget::PerPage {
            files: sink.into_pages(),
        }
    };
    Ok(Box::new(SvgWriter {
        builder: SvgBuilder::new(svg_options, context),
        target,
        title: None,
        page_count: 0,
    }))
}

impl PageWriter for SvgWriter {
    fn set_info(&mut self, info: &DocumentInfo) {
        self.title.clone_from(&info.title);
    }

    fn page(&mut self, page: &DisplayList, extras: &PageExtras) -> Result<(), OutputError> {
        let bounds = page.bounds();
        if bounds.is_empty() || bounds.is_infinite() {
            return Err(OutputError::Unsupported("an SVG page without a size"));
        }
        self.page_count += 1;
        let page_number = self.page_count;
        let is_single = matches!(self.target, SvgTarget::SingleFile { .. });
        self.builder.start_page(bounds, is_single);
        let replay = ReplayOptions {
            cancel: self.builder.context.cancel.clone(),
            ..ReplayOptions::default()
        };
        page.replay(&mut self.builder, &replay)?;
        self.builder.close_all_scopes();

        match &mut self.target {
            SvgTarget::PerPage { files } => {
                self.builder
                    .write_links(&extras.links, |target_page| files.name(target_page + 1));
                let mut out = files.next(Repeat::Refused)?;
                write_svg_header(
                    &mut out,
                    bounds,
                    self.title.as_deref(),
                    &self.builder.format_defs(),
                )?;
                writeln!(out, "<g id=\"page{page_number}\">")?;
                out.write_all(self.builder.body.as_bytes())?;
                out.write_all(b"</g>\n</svg>\n")?;
                out.flush()?;
                Ok(())
            }
            SvgTarget::SingleFile {
                pages, total_bytes, ..
            } => {
                self.builder.write_links(&extras.links, |target_page| {
                    Some(format!("#page{}", target_page + 1))
                });
                let body = std::mem::take(&mut self.builder.body);
                *total_bytes = total_bytes.saturating_add(body.len());
                if *total_bytes > self.builder.context.limits.max_decoded_stream {
                    return Err(OutputError::LimitExceeded("single-file SVG in memory"));
                }
                pages.push(RenderedPage {
                    number: page_number,
                    bounds,
                    body,
                });
                Ok(())
            }
        }
    }

    fn finish(self: Box<Self>) -> Result<(), OutputError> {
        let Self {
            builder,
            target,
            title,
            ..
        } = *self;
        let SvgTarget::SingleFile { mut out, pages, .. } = target else {
            return Ok(());
        };
        let gap = builder.options.page_gap;
        let total_width = pages
            .iter()
            .map(|p| p.bounds.width())
            .fold(0.0_f32, f32::max);
        let total_height = pages.iter().enumerate().fold(0.0_f32, |acc, (idx, p)| {
            acc + p.bounds.height() + if idx > 0 { gap } else { 0.0 }
        });
        let view = if pages.len() == 1 {
            pages[0].bounds
        } else {
            Rect::new(0.0, 0.0, total_width, total_height)
        };
        write_svg_header(&mut out, view, title.as_deref(), &builder.format_defs())?;
        let mut cursor_y = 0.0_f32;
        for (idx, page) in pages.iter().enumerate() {
            if pages.len() == 1 {
                writeln!(out, "<g id=\"page{}\">", page.number)?;
            } else {
                if idx > 0 {
                    cursor_y += gap;
                }
                let shift = Matrix::translate(-page.bounds.x0, cursor_y - page.bounds.y0);
                writeln!(out, "<g id=\"page{}\"{}>", page.number, matrix_attr(shift))?;
                cursor_y += page.bounds.height();
            }
            out.write_all(page.body.as_bytes())?;
            out.write_all(b"</g>\n")?;
        }
        out.write_all(b"</svg>\n")?;
        out.flush()?;
        Ok(())
    }
}

fn write_svg_header(
    out: &mut dyn Write,
    view: Rect,
    title: Option<&str>,
    defs: &str,
) -> std::io::Result<()> {
    writeln!(
        out,
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
         <svg xmlns=\"http://www.w3.org/2000/svg\" version=\"1.1\" \
         width=\"{}pt\" height=\"{}pt\" viewBox=\"{} {} {} {}\">",
        num(view.width()),
        num(view.height()),
        num(view.x0),
        num(view.y0),
        num(view.width()),
        num(view.height()),
    )?;
    if let Some(title) = title.filter(|t| !t.is_empty()) {
        writeln!(out, "<title>{}</title>", escape_text(title))?;
    }
    if !defs.is_empty() {
        out.write_all(defs.as_bytes())?;
    }
    Ok(())
}

fn resolve_link_href(
    target: &LinkTarget,
    page_map: Option<&[usize]>,
    resolve_page: &impl Fn(usize) -> Option<String>,
) -> Option<String> {
    match target {
        LinkTarget::Uri(uri) if !uri.is_empty() => Some(uri.clone()),
        LinkTarget::Internal(dest) => remap_page(page_map, dest.page).and_then(resolve_page),
        LinkTarget::File { path, .. } if !path.is_empty() => Some(path.clone()),
        LinkTarget::Named(name) if !name.is_empty() => Some(format!("#{name}")),
        _ => None,
    }
}

const fn svg_blend_mode(mode: BlendMode) -> &'static str {
    match mode {
        BlendMode::Normal => "normal",
        BlendMode::Multiply => "multiply",
        BlendMode::Screen => "screen",
        BlendMode::Overlay => "overlay",
        BlendMode::Darken => "darken",
        BlendMode::Lighten => "lighten",
        BlendMode::ColorDodge => "color-dodge",
        BlendMode::ColorBurn => "color-burn",
        BlendMode::HardLight => "hard-light",
        BlendMode::SoftLight => "soft-light",
        BlendMode::Difference => "difference",
        BlendMode::Exclusion => "exclusion",
        BlendMode::Hue => "hue",
        BlendMode::Saturation => "saturation",
        BlendMode::Color => "color",
        BlendMode::Luminosity => "luminosity",
    }
}

/// Formats a [`Path`] as an SVG path `d` attribute string.
pub(super) fn path_data(path: &Path) -> String {
    let mut out = String::new();
    for segment in path.segments() {
        if !out.is_empty() {
            out.push(' ');
        }
        match *segment {
            PathSegment::MoveTo(Point { x, y }) => {
                let _ = write!(out, "M{} {}", num(x), num(y));
            }
            PathSegment::LineTo(Point { x, y }) => {
                let _ = write!(out, "L{} {}", num(x), num(y));
            }
            PathSegment::CurveTo(a, b, end) => {
                let _ = write!(
                    out,
                    "C{} {} {} {} {} {}",
                    num(a.x),
                    num(a.y),
                    num(b.x),
                    num(b.y),
                    num(end.x),
                    num(end.y),
                );
            }
            PathSegment::Close => out.push('Z'),
        }
    }
    out
}

/// Formats an SVG `transform="..."` attribute, or an empty string for identity.
pub(super) fn matrix_attr(matrix: Matrix) -> String {
    if matrix == Matrix::IDENTITY {
        return String::new();
    }
    if matrix.a == 1.0 && matrix.b == 0.0 && matrix.c == 0.0 && matrix.d == 1.0 {
        return format!(
            " transform=\"translate({} {})\"",
            num(matrix.e),
            num(matrix.f)
        );
    }
    format!(" transform=\"{}\"", matrix_value(matrix))
}

/// Formats a matrix as an SVG `matrix(a b c d e f)` value.
pub(super) fn matrix_value(matrix: Matrix) -> String {
    format!(
        "matrix({} {} {} {} {} {})",
        num(matrix.a),
        num(matrix.b),
        num(matrix.c),
        num(matrix.d),
        num(matrix.e),
        num(matrix.f),
    )
}

pub(super) fn hex_rgb([r, g, b]: [u8; 3]) -> String {
    format!("#{r:02x}{g:02x}{b:02x}")
}

/// Encodes bytes as standard base64 with `=` padding.
pub(super) fn base64(data: &[u8]) -> String {
    const DIGITS: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut text = String::with_capacity(data.len().div_ceil(3) * 4);
    for group in data.chunks(3) {
        let byte = |index: usize| u32::from(group.get(index).copied().unwrap_or(0));
        let bits = byte(0) << 16 | byte(1) << 8 | byte(2);
        for digit in 0..4 {
            text.push(if digit <= group.len() {
                char::from(DIGITS[(bits >> (18 - 6 * digit) & 63) as usize])
            } else {
                '='
            });
        }
    }
    text
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use rupdf_color::ColorSpace;
    use rupdf_core::xml::Document;
    use rupdf_core::{Matrix, Path, Point, Quad, Rect};
    use rupdf_display::{
        BlendMode, ColorFunction, Destination, DisplayList, Event, FillRule, Group, Link,
        LinkTarget, Mask, MaskKind, Mesh, MeshPart, MeshVertex, Paint, Shading, ShadingKind, Text,
        TextFont, TextSpan, Tile,
    };
    use rupdf_font::WritingMode;

    use super::*;
    use crate::picture::tests::two_pixels;
    use crate::webfont::tests::squares;
    use crate::{WriterOptions, create_writer};

    struct LinearRamp;

    impl ColorFunction for LinearRamp {
        fn eval(&self, input: &[f32], output: &mut [f32]) {
            let t = input[0].clamp(0.0, 1.0);
            output[0] = t;
            if output.len() >= 3 {
                output[1] = 0.0;
                output[2] = 1.0 - t;
            }
        }
    }

    fn text_span(font: &rupdf_font::Font, content: &str) -> TextSpan {
        let mut span = TextSpan::new(
            TextFont::Font(font.clone()),
            Matrix::scale(12.0, -12.0),
            WritingMode::Horizontal,
        );
        for (idx, ch) in content.chars().enumerate() {
            let mut buf = [0; 4];
            span.push(
                font.glyph_for_char(ch),
                Point::new(10.0 + idx as f32 * 7.2, 30.0),
                0.6,
                u32::from(ch),
                ch.encode_utf8(&mut buf),
            );
        }
        span
    }

    fn render_svg(options: &str, pages: &[(&DisplayList, PageExtras)]) -> String {
        let (sink, buffer) = Sink::memory();
        let options = WriterOptions::parse(options).expect("valid options");
        let mut writer = create_writer(OutputFormat::Svg, options, sink).expect("writer");
        let info = DocumentInfo {
            title: Some("SVG Test".to_owned()),
            ..DocumentInfo::default()
        };
        writer.set_info(&info);
        for (page, extras) in pages {
            writer.add_page_with(page, extras).expect("page");
        }
        writer.finish().expect("finish");
        String::from_utf8(buffer.take()).expect("UTF-8")
    }

    #[test]
    fn text_mode_embeds_subset_fonts_and_path_mode_reuses_glyphs() {
        let font = squares("Squares", 1000.0, " AB");
        let mut builder = DisplayList::builder(Rect::new(0.0, 0.0, 100.0, 50.0));
        builder.push(Event::FillText {
            text: Arc::new(Text {
                spans: vec![text_span(&font, "ABA")],
            }),
            transform: Matrix::IDENTITY,
            paint: Paint::rgb(0.2, 0.4, 0.6),
        });
        let page = builder.finish();

        let as_text = render_svg("text=text", &[(&page, PageExtras::default())]);
        assert!(Document::parse(as_text.as_bytes()).is_ok(), "{as_text}");
        assert!(as_text.contains("@font-face"), "{as_text}");
        assert!(as_text.contains("data:font/otf;base64,"), "{as_text}");
        assert!(as_text.contains("<text "), "{as_text}");
        assert!(as_text.contains(">ABA</text>"), "{as_text}");

        let as_path = render_svg("text=path", &[(&page, PageExtras::default())]);
        assert!(Document::parse(as_path.as_bytes()).is_ok(), "{as_path}");
        assert!(!as_path.contains("<text "), "{as_path}");
        // 'A' appears twice and reuses one `<path>` definition via `<use>`.
        assert_eq!(as_path.matches("<path id=\"g").count(), 2, "{as_path}");
        assert_eq!(as_path.matches("<use href=\"#g").count(), 3, "{as_path}");
    }

    #[test]
    fn path_mode_stroked_text_scales_stroke_width_and_dashes_to_glyph_space() {
        let font = squares("Squares", 1000.0, " A");
        let mut builder = DisplayList::builder(Rect::new(0.0, 0.0, 100.0, 50.0));
        let style = Arc::new(StrokeStyle {
            width: 0.6,
            dashes: vec![2.4, 1.2].into(),
            dash_phase: 0.6,
            ..StrokeStyle::default()
        });
        let text = Arc::new(Text {
            spans: vec![text_span(&font, "A")],
        });
        builder.push(Event::StrokeText {
            text: Arc::clone(&text),
            style: Arc::clone(&style),
            transform: Matrix::IDENTITY,
            paint: Paint::rgb(0.1, 0.2, 0.3),
        });
        builder.push(Event::ClipStrokeText {
            text,
            style,
            transform: Matrix::IDENTITY,
        });
        builder.push(Event::PopClip);
        let page = builder.finish();

        let svg = render_svg("text=path", &[(&page, PageExtras::default())]);
        assert!(Document::parse(svg.as_bytes()).is_ok(), "{svg}");
        // 12pt glyph matrix scales 1-em glyph outlines by 12, so a 0.6pt text-space stroke
        // must be emitted as 0.6 / 12 = 0.05 in glyph space (both for StrokeText and ClipStrokeText).
        assert_eq!(svg.matches("stroke-width=\"0.05\"").count(), 2, "{svg}");
        assert!(!svg.contains("stroke-width=\"0.6\""), "{svg}");
        assert!(svg.contains("stroke-dasharray=\"0.2 0.1\""), "{svg}");
        assert!(svg.contains("stroke-dashoffset=\"0.05\""), "{svg}");
    }

    #[test]
    fn gradients_meshes_images_patterns_masks_groups_layers_and_links_work() {
        let mut builder = DisplayList::builder(Rect::new(0.0, 0.0, 200.0, 120.0));
        let image = two_pixels(false, None);

        // Layer with a clip, transparency group, blend mode, and reused images.
        builder.push(Event::BeginLayer(Arc::from("Artwork")));
        let mut clip = Path::new();
        clip.rect(Rect::new(5.0, 5.0, 190.0, 110.0));
        builder.push(Event::ClipPath {
            path: Arc::new(clip),
            rule: FillRule::NonZero,
            transform: Matrix::IDENTITY,
        });
        builder.push(Event::BeginGroup(Arc::new(Group {
            area: Rect::new(5.0, 5.0, 190.0, 110.0),
            transform: Matrix::IDENTITY,
            space: None,
            isolated: true,
            knockout: false,
            blend_mode: BlendMode::Multiply,
            alpha: 0.75,
        })));
        for x in [10.0, 40.0] {
            builder.push(Event::FillImage {
                image: image.clone(),
                transform: Matrix::new(20.0, 0.0, 0.0, 10.0, x, 10.0),
                alpha: 1.0,
                params: ColorParams::default(),
            });
        }
        // Axial linear gradient.
        builder.push(Event::FillShading {
            shading: Arc::new(Shading {
                space: ColorSpace::device_rgb(),
                background: None,
                bbox: Some(Rect::new(10.0, 30.0, 90.0, 50.0)),
                matrix: Matrix::IDENTITY,
                kind: ShadingKind::Axial {
                    start: Point::new(10.0, 30.0),
                    end: Point::new(90.0, 30.0),
                    domain: [0.0, 1.0],
                    extend_start: true,
                    extend_end: true,
                    color: Arc::new(LinearRamp),
                },
            }),
            transform: Matrix::IDENTITY,
            alpha: 1.0,
            params: ColorParams::default(),
        });
        // Nested radial gradient.
        builder.push(Event::FillShading {
            shading: Arc::new(Shading {
                space: ColorSpace::device_rgb(),
                background: None,
                bbox: Some(Rect::new(100.0, 30.0, 160.0, 90.0)),
                matrix: Matrix::IDENTITY,
                kind: ShadingKind::Radial {
                    start: Point::new(130.0, 60.0),
                    start_radius: 2.0,
                    end: Point::new(130.0, 60.0),
                    end_radius: 25.0,
                    domain: [0.0, 1.0],
                    extend_start: true,
                    extend_end: false,
                    color: Arc::new(LinearRamp),
                },
            }),
            transform: Matrix::IDENTITY,
            alpha: 1.0,
            params: ColorParams::default(),
        });
        // Mesh shading (rasterized fallback).
        builder.push(Event::FillShading {
            shading: Arc::new(Shading {
                space: ColorSpace::device_rgb(),
                background: None,
                bbox: Some(Rect::new(10.0, 60.0, 50.0, 90.0)),
                matrix: Matrix::IDENTITY,
                kind: ShadingKind::Mesh(Mesh {
                    parts: Arc::from([MeshPart::Triangle([
                        MeshVertex {
                            point: Point::new(10.0, 60.0),
                            color: Arc::from([1.0, 0.0, 0.0]),
                        },
                        MeshVertex {
                            point: Point::new(50.0, 60.0),
                            color: Arc::from([0.0, 1.0, 0.0]),
                        },
                        MeshVertex {
                            point: Point::new(30.0, 90.0),
                            color: Arc::from([0.0, 0.0, 1.0]),
                        },
                    ])]),
                    color: None,
                }),
            }),
            transform: Matrix::IDENTITY,
            alpha: 1.0,
            params: ColorParams::default(),
        });
        // Pattern tile reused twice.
        for offset in [0.0, 30.0] {
            builder.push(Event::BeginTile(Arc::new(Tile {
                area: Rect::new(0.0, 0.0, 20.0, 20.0),
                cell: Rect::new(0.0, 0.0, 10.0, 10.0),
                x_step: 10.0,
                y_step: 10.0,
                transform: Matrix::translate(60.0 + offset, 60.0),
                id: 77,
            })));
            let mut dot = Path::new();
            dot.rect(Rect::new(60.0 + offset, 60.0, 64.0 + offset, 64.0));
            builder.push(Event::FillPath {
                path: Arc::new(dot),
                rule: FillRule::NonZero,
                transform: Matrix::IDENTITY,
                paint: Paint::rgb(0.0, 0.5, 0.0),
            });
            builder.push(Event::EndTile);
        }
        // Soft mask.
        builder.push(Event::BeginMask(Arc::new(Mask {
            area: Rect::new(10.0, 90.0, 80.0, 110.0),
            transform: Matrix::IDENTITY,
            kind: MaskKind::Luminosity(None),
            transfer: None,
        })));
        let mut bar = Path::new();
        bar.rect(Rect::new(10.0, 90.0, 80.0, 110.0));
        builder.push(Event::FillPath {
            path: Arc::new(bar.clone()),
            rule: FillRule::NonZero,
            transform: Matrix::IDENTITY,
            paint: Paint::gray(0.5),
        });
        builder.push(Event::EndMask);
        builder.push(Event::FillPath {
            path: Arc::new(bar),
            rule: FillRule::NonZero,
            transform: Matrix::IDENTITY,
            paint: Paint::rgb(0.0, 0.0, 1.0),
        });
        builder.push(Event::PopClip);
        builder.push(Event::EndGroup);
        builder.push(Event::PopClip);
        builder.push(Event::EndLayer);

        let page = builder.finish();
        let extras = PageExtras {
            links: vec![
                Link {
                    areas: vec![Quad::from_rect(Rect::new(10.0, 10.0, 30.0, 20.0))],
                    target: LinkTarget::Uri("https://example.com".to_owned()),
                    description: Some("Example".to_owned()),
                },
                Link {
                    areas: vec![Quad::from_rect(Rect::new(40.0, 10.0, 60.0, 20.0))],
                    target: LinkTarget::Internal(Destination::page_top(1)),
                    description: None,
                },
            ],
        };
        let second = DisplayList::builder(Rect::new(0.0, 0.0, 200.0, 80.0)).finish();
        let svg = render_svg(
            "resolution=72",
            &[(&page, extras), (&second, PageExtras::default())],
        );
        assert!(Document::parse(svg.as_bytes()).is_ok(), "{svg}");
        assert!(svg.contains("<linearGradient "), "{svg}");
        assert!(svg.contains("<radialGradient "), "{svg}");
        assert!(svg.contains("<pattern "), "{svg}");
        assert_eq!(svg.matches("<pattern ").count(), 1, "pattern reused");
        assert!(svg.contains("<mask "), "{svg}");
        assert!(svg.contains("mix-blend-mode:multiply"), "{svg}");
        assert!(svg.contains("isolation:isolate"), "{svg}");
        assert!(svg.contains("data-layer=\"Artwork\""), "{svg}");
        assert!(svg.contains("href=\"https://example.com\""), "{svg}");
        assert!(svg.contains("href=\"#page2\""), "{svg}");
        assert!(svg.contains("id=\"page1\"") && svg.contains("id=\"page2\""));

        // Per-page mode refuses a second page on a single stream.
        let (sink, _) = Sink::memory();
        let mut writer = create_writer(
            OutputFormat::Svg,
            WriterOptions::parse("single-file=no").expect("valid"),
            sink,
        )
        .expect("writer");
        writer.add_page(&second).expect("first");
        assert!(matches!(
            writer.add_page(&second),
            Err(OutputError::OnePagePerFile)
        ));
    }

    #[test]
    fn no_reuse_images_inlines_images() {
        let mut builder = DisplayList::builder(Rect::new(0.0, 0.0, 50.0, 50.0));
        let img = two_pixels(false, None);
        for x in [0.0, 20.0] {
            builder.push(Event::FillImage {
                image: img.clone(),
                transform: Matrix::new(10.0, 0.0, 0.0, 10.0, x, 0.0),
                alpha: 1.0,
                params: ColorParams::default(),
            });
        }
        let page = builder.finish();
        let svg = render_svg("no-reuse-images", &[(&page, PageExtras::default())]);
        assert!(Document::parse(svg.as_bytes()).is_ok(), "{svg}");
        assert_eq!(svg.matches("<image ").count(), 2);
        assert!(!svg.contains("<use "));
    }

    #[test]
    fn svg_remaps_internal_links_with_page_map_and_drops_excluded_pages() {
        let page = DisplayList::builder(Rect::new(0.0, 0.0, 100.0, 100.0)).finish();
        let extras = PageExtras {
            links: vec![
                Link {
                    areas: vec![Quad::from_rect(Rect::new(10.0, 10.0, 40.0, 30.0))],
                    target: LinkTarget::Internal(Destination::page_top(9)),
                    description: None,
                },
                Link {
                    areas: vec![Quad::from_rect(Rect::new(10.0, 50.0, 40.0, 70.0))],
                    target: LinkTarget::Internal(Destination::page_top(1)),
                    description: None,
                },
            ],
        };
        let mut map = [usize::MAX; 12];
        for (out_idx, src_idx) in (4..10).enumerate() {
            map[src_idx] = out_idx;
        }
        let (sink, buffer) = Sink::memory();
        let options = WriterOptions::default().with_page_map(Some(&map));
        let mut writer = create_writer(OutputFormat::Svg, options, sink).expect("writer");
        writer.add_page_with(&page, &extras).expect("page");
        writer.finish().expect("finish");
        let svg = String::from_utf8(buffer.take()).expect("UTF-8");
        assert!(svg.contains("href=\"#page6\""), "{svg}");
        assert!(!svg.contains("href=\"#page2\""), "{svg}");
        assert!(!svg.contains("href=\"#page10\""), "{svg}");
    }
}
