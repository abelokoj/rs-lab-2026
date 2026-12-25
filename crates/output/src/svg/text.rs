//! SVG text output: `<text>` with embedded subset fonts, reusable `<path>` glyphs,
//! Type 3 glyph programs, and OpenType color glyphs.

use std::collections::{BTreeMap, HashMap};
use std::fmt::Write as _;

use rupdf_codec::image::{AlphaMode, ImageData, SampleModel, encode};
use rupdf_core::number::format_real_f32 as num;
use rupdf_core::xml::{escape_attribute, escape_text};
use rupdf_core::{ColorRgba8, Matrix, Point, Rect};
use rupdf_display::{
    DeviceError, GlyphDrawing, Paint, StrokeStyle, Text, TextFont, TextGlyph, TextSpan,
};
use rupdf_font::{
    BitmapPixels, ColorGlyph, CompositeMode, Font, GlyphBitmap, GlyphColor, GlyphId,
    GradientExtend, GradientStop, PaintBrush, PaintNode, WritingMode,
};

use super::{SvgBuilder, TextMode, base64, hex_rgb, matrix_attr, path_data};
use crate::picture::Picture;
use crate::webfont;

/// Maximum nested Type 3 / SVG glyph program depth.
const MAX_PROGRAM_DEPTH: usize = 4;
/// Maximum nested COLR paint layers.
const MAX_COLOR_DEPTH: usize = 64;

/// How a text event is painted.
pub(super) enum TextPaint<'a> {
    Fill(&'a Paint),
    Stroke(&'a Paint, &'a StrokeStyle),
    Ignore,
}

/// Collects subset OpenType fonts for `<text>` elements across one page or a single-file SVG.
#[derive(Default)]
pub(super) struct FontCollector {
    /// Active subset slots for each `Font::id()`. A font splits into extra subsets past `MAX_GLYPHS`.
    by_font: HashMap<u64, Vec<usize>>,
    subsets: Vec<FontSubset>,
}

struct FontSubset {
    family: String,
    font: Font,
    /// Maps assigned Unicode char -> glyph ID in `font`.
    char_to_glyph: BTreeMap<char, Option<GlyphId>>,
    /// Reverse lookup so the same `(glyph_id, preferred_char)` reuses its assigned character.
    glyph_to_char: HashMap<(Option<u32>, Option<char>), char>,
    next_pua: u32,
}

impl FontSubset {
    fn new(family: String, font: Font) -> Self {
        Self {
            family,
            font,
            char_to_glyph: BTreeMap::new(),
            glyph_to_char: HashMap::new(),
            next_pua: 0xE000,
        }
    }

    fn assign(&mut self, glyph_id: Option<GlyphId>, preferred: Option<char>) -> Option<char> {
        let key = (glyph_id.map(|g| g.0), preferred);
        if let Some(&ch) = self.glyph_to_char.get(&key) {
            return Some(ch);
        }
        if self.char_to_glyph.len() >= webfont::MAX_GLYPHS {
            return None;
        }
        // Use the real Unicode character when safe and not already taken by a different glyph.
        if let Some(ch) = preferred.filter(|&c| is_direct_xml_char(c)) {
            match self.char_to_glyph.get(&ch) {
                Some(&existing) if existing == glyph_id => {
                    self.glyph_to_char.insert(key, ch);
                    return Some(ch);
                }
                None => {
                    self.char_to_glyph.insert(ch, glyph_id);
                    self.glyph_to_char.insert(key, ch);
                    return Some(ch);
                }
                Some(_) => {}
            }
        }
        // Otherwise allocate a Private Use Area BMP character.
        while self.next_pua <= 0xF8FF {
            let code = self.next_pua;
            self.next_pua += 1;
            if let Some(ch) = char::from_u32(code)
                && !self.char_to_glyph.contains_key(&ch)
            {
                self.char_to_glyph.insert(ch, glyph_id);
                self.glyph_to_char.insert(key, ch);
                return Some(ch);
            }
        }
        None
    }
}

/// Characters that fit safely in XML 1.0 text and BMP `cmap` format 4 without whitespace collapse issues.
fn is_direct_xml_char(c: char) -> bool {
    let code = u32::from(c);
    (0x20..0xFFFE).contains(&code) && !(0xE000..=0xF8FF).contains(&code)
}

/// Computes the effective linear scale mapping 1-em glyph space into text space.
fn glyph_to_text_scale(matrix: Matrix) -> f32 {
    let exp = matrix.expansion();
    if exp.is_finite() && exp > 1e-6 {
        return exp;
    }
    let hypot = matrix.c.hypot(matrix.d).max(matrix.a.hypot(matrix.b));
    if hypot.is_finite() && hypot > 1e-6 {
        hypot
    } else {
        1.0
    }
}

/// Scales text-space stroke widths, dash lengths, and dash phase into local element space.
fn scale_stroke_style(style: &StrokeStyle, divisor: f32) -> StrokeStyle {
    if !divisor.is_finite() || divisor <= 1e-6 || (divisor - 1.0).abs() <= 1e-6 {
        return style.clone();
    }
    let mut scaled = style.clone();
    if scaled.width > 0.0 {
        scaled.width /= divisor;
    }
    if !scaled.dashes.is_empty() {
        scaled.dashes = scaled.dashes.iter().map(|&d| d / divisor).collect();
        scaled.dash_phase /= divisor;
    }
    scaled
}

impl FontCollector {
    /// Assigns a `(family_name, char)` for one glyph in an embedded subset font.
    pub(super) fn assign(
        &mut self,
        font: &Font,
        glyph_id: Option<GlyphId>,
        text: &str,
    ) -> (String, char) {
        let mut chars = text.chars();
        let preferred = chars.next().filter(|_| chars.next().is_none());
        let font_id = font.id();
        if let Some(indices) = self.by_font.get(&font_id) {
            for &index in indices {
                if let Some(ch) = self.subsets[index].assign(glyph_id, preferred) {
                    return (self.subsets[index].family.clone(), ch);
                }
            }
        }
        let family = format!("f{}", self.subsets.len() + 1);
        let mut subset = FontSubset::new(family.clone(), font.clone());
        let ch = subset.assign(glyph_id, preferred).unwrap_or('\u{E000}');
        let index = self.subsets.len();
        self.subsets.push(subset);
        self.by_font.entry(font_id).or_default().push(index);
        (family, ch)
    }

    /// Builds `@font-face` CSS rules for every collected subset font.
    pub(super) fn css(&self) -> String {
        if self.subsets.is_empty() {
            return String::new();
        }
        let mut css = String::new();
        for subset in &self.subsets {
            let glyphs: Vec<(char, Option<GlyphId>)> = subset
                .char_to_glyph
                .iter()
                .map(|(&ch, &gid)| (ch, gid))
                .collect();
            let otf = webfont::build(&subset.family, &subset.font, &glyphs);
            let _ = writeln!(
                css,
                "@font-face{{font-family:\"{}\";src:url(\"data:font/otf;base64,{}\") \
                 format(\"opentype\");}}",
                subset.family,
                base64(&otf),
            );
        }
        css
    }

    pub(super) fn clear(&mut self) {
        self.by_font.clear();
        self.subsets.clear();
    }
}

impl SvgBuilder {
    /// Emits a `FillText`, `StrokeText`, or `IgnoreText` event.
    pub(super) fn draw_text(
        &mut self,
        text: &Text,
        transform: Matrix,
        mode: TextPaint<'_>,
    ) -> Result<(), DeviceError> {
        let (fill_color, stroke_info) = match mode {
            TextPaint::Fill(paint) => {
                let effective = self.paint_override.as_ref().unwrap_or(paint);
                if effective.alpha <= 0.0 {
                    return Ok(());
                }
                let rgb = self.color_rgb(&effective.space, &effective.components, effective.params);
                (Some((rgb, effective.alpha)), None)
            }
            TextPaint::Stroke(paint, style) => {
                let effective = self.paint_override.as_ref().unwrap_or(paint);
                if effective.alpha <= 0.0 {
                    return Ok(());
                }
                let rgb = self.color_rgb(&effective.space, &effective.components, effective.params);
                (None, Some((rgb, effective.alpha, style)))
            }
            TextPaint::Ignore => {
                if self.options.text_mode == TextMode::Path {
                    return Ok(());
                }
                (None, None)
            }
        };

        for span in &text.spans {
            if span.glyphs.is_empty() {
                continue;
            }
            match &span.font {
                TextFont::Program(program) => {
                    let fallback_paint = match mode {
                        TextPaint::Fill(paint) | TextPaint::Stroke(paint, _) => {
                            Some(self.paint_override.clone().unwrap_or_else(|| paint.clone()))
                        }
                        TextPaint::Ignore => None,
                    };
                    if let Some(paint) = fallback_paint {
                        for glyph in &span.glyphs {
                            let Some(id) = glyph.id else { continue };
                            let glyph_matrix = span.glyph_matrix(glyph).concat(transform);
                            if let Some(drawing) = program.glyph(id) {
                                match drawing {
                                    GlyphDrawing::Colored(list) => {
                                        self.replay_program(&list, glyph_matrix, None)?;
                                    }
                                    GlyphDrawing::Shape(list) => {
                                        self.replay_program(
                                            &list,
                                            glyph_matrix,
                                            Some(paint.clone()),
                                        )?;
                                    }
                                }
                            }
                        }
                    }
                }
                TextFont::Font(font) => {
                    self.draw_font_span(span, font, transform, fill_color, stroke_info)?;
                }
            }
        }
        Ok(())
    }

    /// Emits `ClipText` or `ClipStrokeText` as a clip path or luminance/alpha mask.
    pub(super) fn clip_text(
        &mut self,
        text: &Text,
        transform: Matrix,
        stroke: Option<&StrokeStyle>,
    ) {
        let mut shapes = String::new();
        for span in &text.spans {
            let TextFont::Font(font) = &span.font else {
                continue;
            };
            for glyph in &span.glyphs {
                let Some(id) = glyph.id else { continue };
                let Some(outline) = font.outline(id) else {
                    continue;
                };
                if outline.is_empty() {
                    continue;
                }
                let glyph_matrix = span.glyph_matrix(glyph);
                let matrix = glyph_matrix.concat(transform);
                if let Some(style) = stroke {
                    let scaled = scale_stroke_style(style, glyph_to_text_scale(glyph_matrix));
                    let attrs = self.stroke_attrs(&scaled, "#ffffff", 1.0);
                    let _ = writeln!(
                        shapes,
                        "<path d=\"{}\" fill=\"none\"{attrs}{}/>",
                        path_data(&outline),
                        matrix_attr(matrix),
                    );
                } else {
                    let _ = writeln!(
                        shapes,
                        "<path d=\"{}\"{}/>",
                        path_data(&outline),
                        matrix_attr(matrix),
                    );
                }
            }
        }
        if stroke.is_some() {
            let id = self.alloc_id("m");
            let bounds = self.page_bounds;
            self.push_def(format!(
                "<mask id=\"{id}\" maskUnits=\"userSpaceOnUse\" x=\"{}\" y=\"{}\" \
                 width=\"{}\" height=\"{}\" mask-type=\"luminance\" \
                 style=\"mask-type:luminance\">\n{shapes}</mask>",
                num(bounds.x0),
                num(bounds.y0),
                num(bounds.width()),
                num(bounds.height()),
            ));
            self.push_clip_scope(format!("<g mask=\"url(#{id})\">\n"), None);
        } else {
            let id = self.alloc_id("c");
            self.push_def(format!("<clipPath id=\"{id}\">\n{shapes}</clipPath>"));
            let clip_rect = transform.transform_rect(text.bounds());
            self.push_clip_scope(format!("<g clip-path=\"url(#{id})\">\n"), Some(clip_rect));
        }
    }

    fn draw_font_span(
        &mut self,
        span: &TextSpan,
        font: &Font,
        transform: Matrix,
        fill: Option<([u8; 3], f32)>,
        stroke: Option<([u8; 3], f32, &StrokeStyle)>,
    ) -> Result<(), DeviceError> {
        let mut plain_glyphs: Vec<&TextGlyph> = Vec::new();
        for glyph in &span.glyphs {
            if let Some(id) = glyph.id
                && stroke.is_none()
                && let Some((fg_rgb, fg_alpha)) = fill
                && let Some(color_glyph) = font.color_glyph(id)
            {
                if !plain_glyphs.is_empty() {
                    self.emit_plain_glyphs(span, font, &plain_glyphs, transform, fill, stroke);
                    plain_glyphs.clear();
                }
                let matrix = span.glyph_matrix(glyph).concat(transform);
                self.draw_color_glyph(font, id, &color_glyph, matrix, fg_rgb, fg_alpha)?;
                continue;
            }
            plain_glyphs.push(glyph);
        }
        if !plain_glyphs.is_empty() {
            self.emit_plain_glyphs(span, font, &plain_glyphs, transform, fill, stroke);
        }
        Ok(())
    }

    fn emit_plain_glyphs(
        &mut self,
        span: &TextSpan,
        font: &Font,
        glyphs: &[&TextGlyph],
        transform: Matrix,
        fill: Option<([u8; 3], f32)>,
        stroke: Option<([u8; 3], f32, &StrokeStyle)>,
    ) {
        match self.options.text_mode {
            TextMode::Path => {
                for glyph in glyphs {
                    let Some(id) = glyph.id else { continue };
                    let glyph_matrix = span.glyph_matrix(glyph);
                    let matrix = glyph_matrix.concat(transform);
                    let scaled_stroke = stroke.map(|(rgb, alpha, style)| {
                        (
                            rgb,
                            alpha,
                            scale_stroke_style(style, glyph_to_text_scale(glyph_matrix)),
                        )
                    });
                    self.emit_glyph_path(
                        font,
                        id,
                        matrix,
                        fill,
                        scaled_stroke
                            .as_ref()
                            .map(|(rgb, alpha, style)| (*rgb, *alpha, style)),
                    );
                }
            }
            TextMode::Text => {
                self.emit_text_elements(span, font, glyphs, transform, fill, stroke);
            }
        }
    }

    /// Emits one glyph outline as a `<path>` (reused in `<defs>` when `reuse_glyphs` is on).
    fn emit_glyph_path(
        &mut self,
        font: &Font,
        id: GlyphId,
        matrix: Matrix,
        fill: Option<([u8; 3], f32)>,
        stroke: Option<([u8; 3], f32, &StrokeStyle)>,
    ) {
        let paint_attrs = self.text_paint_attrs(fill, stroke);
        if self.options.reuse_glyphs {
            let key = (font.id(), id.0);
            let def_id = if let Some(existing) = self.glyph_ids.get(&key) {
                existing.clone()
            } else {
                let Some(outline) = font.outline(id).filter(|path| !path.is_empty()) else {
                    return;
                };
                let def_id = self.alloc_id("g");
                self.push_def(format!(
                    "<path id=\"{def_id}\" d=\"{}\"/>",
                    path_data(&outline)
                ));
                self.glyph_ids.insert(key, def_id.clone());
                def_id
            };
            let line = format!(
                "<use href=\"#{def_id}\"{paint_attrs}{}/>\n",
                matrix_attr(matrix)
            );
            self.push_body(&line);
        } else {
            let Some(outline) = font.outline(id).filter(|path| !path.is_empty()) else {
                return;
            };
            let line = format!(
                "<path d=\"{}\"{paint_attrs}{}/>\n",
                path_data(&outline),
                matrix_attr(matrix),
            );
            self.push_body(&line);
        }
    }

    /// Emits `<text>` elements for a run of glyphs, embedding subset fonts when enabled.
    fn emit_text_elements(
        &mut self,
        span: &TextSpan,
        font: &Font,
        glyphs: &[&TextGlyph],
        transform: Matrix,
        fill: Option<([u8; 3], f32)>,
        stroke: Option<([u8; 3], f32, &StrokeStyle)>,
    ) {
        let linear = Matrix {
            e: 0.0,
            f: 0.0,
            ..span.matrix
        }
        .concat(Matrix {
            e: 0.0,
            f: 0.0,
            ..transform
        });
        let size = linear.c.hypot(linear.d);
        let size = if size > 1e-4 {
            size
        } else {
            linear.expansion()
        };
        if !(linear.is_finite() && size.is_finite() && size > 1e-4) {
            return;
        }
        // Maps SVG `<text font-size="size">` user coordinates to page space (around origin).
        let text_linear = Matrix::scale(1.0 / size, -1.0 / size).concat(linear);
        let is_upright = (text_linear.a - 1.0).abs() < 1e-3
            && text_linear.b.abs() < 1e-3
            && text_linear.c.abs() < 1e-3
            && (text_linear.d - 1.0).abs() < 1e-3;
        let span_scale = glyph_to_text_scale(span.matrix);
        let scaled_stroke = stroke
            .map(|(rgb, alpha, style)| (rgb, alpha, scale_stroke_style(style, span_scale / size)));
        let paint_attrs = self.text_paint_attrs(
            fill,
            scaled_stroke
                .as_ref()
                .map(|(rgb, alpha, style)| (*rgb, *alpha, style)),
        );

        if self.options.embed_fonts {
            // Group consecutive glyphs that land in the same subset family.
            let mut entries: Vec<(String, char, Point)> = Vec::with_capacity(glyphs.len());
            for glyph in glyphs {
                let text = span.glyph_text(glyph);
                let (family, ch) = self.fonts.assign(font, glyph.id, text);
                let pos = transform.transform_point(glyph.origin);
                entries.push((family, ch, pos));
            }
            for run in entries.chunk_by(|a, b| a.0 == b.0) {
                let Some((family, _, first_pos)) = run.first() else {
                    continue;
                };
                self.write_svg_text_run(
                    family,
                    None,
                    size,
                    is_upright,
                    text_linear,
                    *first_pos,
                    span.writing_mode,
                    &paint_attrs,
                    run.iter().map(|(_, ch, pos)| (*ch, *pos)),
                );
            }
        } else {
            let mut style_extra = String::new();
            if font.is_bold() {
                style_extra.push_str(" font-weight=\"bold\"");
            }
            if font.is_italic() {
                style_extra.push_str(" font-style=\"italic\"");
            }
            let family = clean_css_family(font);
            let mut pairs: Vec<(String, Point)> = Vec::with_capacity(glyphs.len());
            for glyph in glyphs {
                let text = span.glyph_text(glyph);
                let pos = transform.transform_point(glyph.origin);
                let content = if text.is_empty() {
                    glyph
                        .id
                        .and_then(|id| font.char_for_glyph(id))
                        .map_or_else(String::new, |c| c.to_string())
                } else {
                    text.to_owned()
                };
                if !content.is_empty() {
                    pairs.push((content, pos));
                }
            }
            if let Some((_, first_pos)) = pairs.first() {
                self.write_svg_text_strings(
                    &family,
                    Some(&style_extra),
                    size,
                    is_upright,
                    text_linear,
                    *first_pos,
                    span.writing_mode,
                    &paint_attrs,
                    &pairs,
                );
            }
        }
    }

    #[expect(clippy::too_many_arguments, reason = "SVG text run formatting")]
    fn write_svg_text_run(
        &mut self,
        family: &str,
        extra_attrs: Option<&str>,
        size: f32,
        is_upright: bool,
        text_linear: Matrix,
        first_pos: Point,
        writing_mode: WritingMode,
        paint_attrs: &str,
        chars: impl Iterator<Item = (char, Point)>,
    ) {
        let items: Vec<(char, Point)> = chars.collect();
        if items.is_empty() {
            return;
        }
        let run_matrix = Matrix {
            e: first_pos.x,
            f: first_pos.y,
            ..text_linear
        };
        let inverse = (!is_upright).then(|| run_matrix.invert()).flatten();
        let mut xs = Vec::with_capacity(items.len());
        let mut ys = Vec::with_capacity(items.len());
        let mut text = String::with_capacity(items.len());
        let mut all_bmp = true;
        for &(ch, pos) in &items {
            all_bmp &= u32::from(ch) <= 0xFFFF;
            let local = match inverse {
                Some(inv) => inv.transform_point(pos),
                None => pos,
            };
            xs.push(local.x);
            ys.push(local.y);
            text.push(ch);
        }

        let mut out = format!(
            "<text xml:space=\"preserve\" font-family=\"{}\" font-size=\"{}\"",
            escape_attribute(family),
            num(size),
        );
        if let Some(extra) = extra_attrs {
            out.push_str(extra);
        }
        if writing_mode == WritingMode::Vertical {
            out.push_str(" writing-mode=\"tb\"");
        }
        out.push_str(paint_attrs);
        if !is_upright && inverse.is_some() {
            out.push_str(&matrix_attr(run_matrix));
        }

        if all_bmp {
            let x_list: Vec<String> = xs.iter().map(|&v| num(v)).collect();
            let same_y = ys.iter().all(|&y| (y - ys[0]).abs() < 1e-3);
            let y_attr = if same_y {
                num(ys[0])
            } else {
                ys.iter().map(|&v| num(v)).collect::<Vec<_>>().join(" ")
            };
            let _ = writeln!(
                out,
                " x=\"{}\" y=\"{y_attr}\">{}</text>",
                x_list.join(" "),
                escape_text(&text),
            );
        } else {
            out.push('>');
            for ((ch, _), (&x, &y)) in items.iter().zip(xs.iter().zip(&ys)) {
                let mut buf = [0; 4];
                let _ = write!(
                    out,
                    "<tspan x=\"{}\" y=\"{}\">{}</tspan>",
                    num(x),
                    num(y),
                    escape_text(ch.encode_utf8(&mut buf)),
                );
            }
            out.push_str("</text>\n");
        }
        self.push_body(&out);
    }

    #[expect(clippy::too_many_arguments, reason = "SVG text run formatting")]
    fn write_svg_text_strings(
        &mut self,
        family: &str,
        extra_attrs: Option<&str>,
        size: f32,
        is_upright: bool,
        text_linear: Matrix,
        first_pos: Point,
        writing_mode: WritingMode,
        paint_attrs: &str,
        items: &[(String, Point)],
    ) {
        let run_matrix = Matrix {
            e: first_pos.x,
            f: first_pos.y,
            ..text_linear
        };
        let inverse = (!is_upright).then(|| run_matrix.invert()).flatten();
        let mut out = format!(
            "<text xml:space=\"preserve\" font-family=\"{}\" font-size=\"{}\"",
            escape_attribute(family),
            num(size),
        );
        if let Some(extra) = extra_attrs {
            out.push_str(extra);
        }
        if writing_mode == WritingMode::Vertical {
            out.push_str(" writing-mode=\"tb\"");
        }
        out.push_str(paint_attrs);
        if !is_upright && inverse.is_some() {
            out.push_str(&matrix_attr(run_matrix));
        }
        out.push('>');
        for (content, pos) in items {
            let local = match inverse {
                Some(inv) => inv.transform_point(*pos),
                None => *pos,
            };
            let _ = write!(
                out,
                "<tspan x=\"{}\" y=\"{}\">{}</tspan>",
                num(local.x),
                num(local.y),
                escape_text(content),
            );
        }
        out.push_str("</text>\n");
        self.push_body(&out);
    }

    fn text_paint_attrs(
        &self,
        fill: Option<([u8; 3], f32)>,
        stroke: Option<([u8; 3], f32, &StrokeStyle)>,
    ) -> String {
        let mut attrs = String::new();
        match fill {
            Some((rgb, alpha)) => {
                let _ = write!(attrs, " fill=\"{}\"", hex_rgb(rgb));
                if alpha < 1.0 {
                    let _ = write!(attrs, " fill-opacity=\"{}\"", num(alpha.clamp(0.0, 1.0)));
                }
            }
            None => attrs.push_str(" fill=\"none\""),
        }
        if let Some((rgb, alpha, style)) = stroke {
            attrs.push_str(&self.stroke_attrs(style, &hex_rgb(rgb), alpha));
        }
        attrs
    }

    fn replay_program(
        &mut self,
        list: &rupdf_display::DisplayList,
        transform: Matrix,
        paint_override: Option<Paint>,
    ) -> Result<(), DeviceError> {
        if self.program_depth >= MAX_PROGRAM_DEPTH {
            self.context
                .diagnostics
                .warn("glyph program left out: nested too deeply");
            return Ok(());
        }
        self.program_depth += 1;
        let result = self.replay_nested(list, transform, paint_override);
        self.program_depth -= 1;
        result
    }

    fn draw_color_glyph(
        &mut self,
        font: &Font,
        id: GlyphId,
        color_glyph: &ColorGlyph,
        matrix: Matrix,
        fg_rgb: [u8; 3],
        fg_alpha: f32,
    ) -> Result<(), DeviceError> {
        match color_glyph {
            ColorGlyph::Paint(nodes) => {
                let mut open = String::from("<g");
                open.push_str(&matrix_attr(matrix));
                if fg_alpha < 1.0 {
                    let _ = write!(open, " opacity=\"{}\"", num(fg_alpha.clamp(0.0, 1.0)));
                }
                open.push_str(">\n");
                self.push_body(&open);
                self.draw_colr_nodes(nodes, fg_rgb, 0);
                self.push_body("</g>\n");
                Ok(())
            }
            ColorGlyph::Bitmap(bitmap) => {
                if let Some(picture) = bitmap_to_picture(bitmap) {
                    let b = bitmap.bounds;
                    let rect_to_em = Matrix::new(b.width(), 0.0, 0.0, b.height(), b.x0, b.y0);
                    self.write_image_matrix(&picture, rect_to_em.concat(matrix), fg_alpha, false);
                }
                Ok(())
            }
            ColorGlyph::Svg(svg_bytes) => {
                if let Some(renderer) = self.context.svg_glyphs.clone()
                    && let Some(list) = renderer.draw(font, id, svg_bytes)
                {
                    return self.replay_program(&list, matrix, None);
                }
                self.emit_glyph_path(font, id, matrix, Some((fg_rgb, fg_alpha)), None);
                Ok(())
            }
            _ => {
                self.emit_glyph_path(font, id, matrix, Some((fg_rgb, fg_alpha)), None);
                Ok(())
            }
        }
    }

    fn draw_colr_nodes(&mut self, nodes: &[PaintNode], fg_rgb: [u8; 3], depth: usize) {
        if depth > MAX_COLOR_DEPTH {
            return;
        }
        for node in nodes {
            match node {
                PaintNode::Fill(brush) => self.draw_colr_brush(brush, fg_rgb),
                PaintNode::Transform(matrix, children) => {
                    self.push_body(&format!("<g{}>\n", matrix_attr(*matrix)));
                    self.draw_colr_nodes(children, fg_rgb, depth + 1);
                    self.push_body("</g>\n");
                }
                PaintNode::ClipPath(path, children) => {
                    let id = self.alloc_id("c");
                    self.push_def(format!(
                        "<clipPath id=\"{id}\"><path d=\"{}\"/></clipPath>",
                        path_data(path)
                    ));
                    self.push_body(&format!("<g clip-path=\"url(#{id})\">\n"));
                    self.draw_colr_nodes(children, fg_rgb, depth + 1);
                    self.push_body("</g>\n");
                }
                PaintNode::ClipRect(rect, children) => {
                    let id = self.alloc_id("c");
                    self.push_def(format!(
                        "<clipPath id=\"{id}\"><rect x=\"{}\" y=\"{}\" width=\"{}\" \
                         height=\"{}\"/></clipPath>",
                        num(rect.x0),
                        num(rect.y0),
                        num(rect.width()),
                        num(rect.height()),
                    ));
                    self.push_body(&format!("<g clip-path=\"url(#{id})\">\n"));
                    self.draw_colr_nodes(children, fg_rgb, depth + 1);
                    self.push_body("</g>\n");
                }
                PaintNode::Layer(mode, children) => {
                    let blend = colr_blend_mode(*mode);
                    let open = match blend {
                        Some(mode_name) => {
                            format!("<g style=\"mix-blend-mode:{mode_name};isolation:isolate\">\n")
                        }
                        None => "<g style=\"isolation:isolate\">\n".to_owned(),
                    };
                    self.push_body(&open);
                    self.draw_colr_nodes(children, fg_rgb, depth + 1);
                    self.push_body("</g>\n");
                }
                _ => {}
            }
        }
    }

    fn draw_colr_brush(&mut self, brush: &PaintBrush, fg_rgb: [u8; 3]) {
        // An em-space rect large enough to cover any glyph clip.
        let cover = Rect::new(-4.0, -4.0, 4.0, 4.0);
        match brush {
            PaintBrush::Solid(color) => {
                let (rgb, alpha) = resolve_glyph_color(*color, fg_rgb);
                let mut out = format!(
                    "<rect x=\"{}\" y=\"{}\" width=\"{}\" height=\"{}\" fill=\"{}\"",
                    num(cover.x0),
                    num(cover.y0),
                    num(cover.width()),
                    num(cover.height()),
                    hex_rgb(rgb),
                );
                if alpha < 1.0 {
                    let _ = write!(out, " fill-opacity=\"{}\"", num(alpha));
                }
                out.push_str("/>\n");
                self.push_body(&out);
            }
            PaintBrush::Linear {
                start,
                end,
                stops,
                extend,
            } => {
                let id = self.alloc_id("gr");
                let mut def = format!(
                    "<linearGradient id=\"{id}\" gradientUnits=\"userSpaceOnUse\" \
                     x1=\"{}\" y1=\"{}\" x2=\"{}\" y2=\"{}\" spreadMethod=\"{}\">",
                    num(start.x),
                    num(start.y),
                    num(end.x),
                    num(end.y),
                    spread_method(*extend),
                );
                write_colr_stops(&mut def, stops, fg_rgb);
                def.push_str("</linearGradient>");
                self.push_def(def);
                self.push_body(&format!(
                    "<rect x=\"{}\" y=\"{}\" width=\"{}\" height=\"{}\" fill=\"url(#{id})\"/>\n",
                    num(cover.x0),
                    num(cover.y0),
                    num(cover.width()),
                    num(cover.height()),
                ));
            }
            PaintBrush::Radial {
                start,
                start_radius,
                end,
                end_radius,
                stops,
                extend,
            } => {
                let id = self.alloc_id("gr");
                let mut def = format!(
                    "<radialGradient id=\"{id}\" gradientUnits=\"userSpaceOnUse\" \
                     cx=\"{}\" cy=\"{}\" r=\"{}\" fx=\"{}\" fy=\"{}\" fr=\"{}\" \
                     spreadMethod=\"{}\">",
                    num(end.x),
                    num(end.y),
                    num(end_radius.max(0.0)),
                    num(start.x),
                    num(start.y),
                    num(start_radius.max(0.0)),
                    spread_method(*extend),
                );
                write_colr_stops(&mut def, stops, fg_rgb);
                def.push_str("</radialGradient>");
                self.push_def(def);
                self.push_body(&format!(
                    "<rect x=\"{}\" y=\"{}\" width=\"{}\" height=\"{}\" fill=\"url(#{id})\"/>\n",
                    num(cover.x0),
                    num(cover.y0),
                    num(cover.width()),
                    num(cover.height()),
                ));
            }
            PaintBrush::Sweep { stops, .. } => {
                // SVG has no native conic gradient; approximate with the first stop color.
                if let Some(first) = stops.first() {
                    let (rgb, alpha) = resolve_glyph_color(first.color, fg_rgb);
                    let mut out = format!(
                        "<rect x=\"{}\" y=\"{}\" width=\"{}\" height=\"{}\" fill=\"{}\"",
                        num(cover.x0),
                        num(cover.y0),
                        num(cover.width()),
                        num(cover.height()),
                        hex_rgb(rgb),
                    );
                    if alpha < 1.0 {
                        let _ = write!(out, " fill-opacity=\"{}\"", num(alpha));
                    }
                    out.push_str("/>\n");
                    self.push_body(&out);
                }
            }
            _ => {}
        }
    }
}

fn resolve_glyph_color(color: GlyphColor, fg_rgb: [u8; 3]) -> ([u8; 3], f32) {
    match color {
        GlyphColor::Fixed(ColorRgba8 { r, g, b, a }) => ([r, g, b], f32::from(a) / 255.0),
        GlyphColor::Foreground { alpha } => (fg_rgb, alpha.clamp(0.0, 1.0)),
    }
}

fn write_colr_stops(out: &mut String, stops: &[GradientStop], fg_rgb: [u8; 3]) {
    for stop in stops {
        let (rgb, alpha) = resolve_glyph_color(stop.color, fg_rgb);
        let _ = write!(
            out,
            "<stop offset=\"{}\" stop-color=\"{}\"",
            num(stop.offset.clamp(0.0, 1.0)),
            hex_rgb(rgb),
        );
        if alpha < 1.0 {
            let _ = write!(out, " stop-opacity=\"{}\"", num(alpha));
        }
        out.push_str("/>");
    }
}

const fn spread_method(extend: GradientExtend) -> &'static str {
    match extend {
        GradientExtend::Pad => "pad",
        GradientExtend::Repeat => "repeat",
        GradientExtend::Reflect => "reflect",
    }
}

const fn colr_blend_mode(mode: CompositeMode) -> Option<&'static str> {
    Some(match mode {
        CompositeMode::Multiply => "multiply",
        CompositeMode::Screen => "screen",
        CompositeMode::Overlay => "overlay",
        CompositeMode::Darken => "darken",
        CompositeMode::Lighten => "lighten",
        CompositeMode::ColorDodge => "color-dodge",
        CompositeMode::ColorBurn => "color-burn",
        CompositeMode::HardLight => "hard-light",
        CompositeMode::SoftLight => "soft-light",
        CompositeMode::Difference => "difference",
        CompositeMode::Exclusion => "exclusion",
        CompositeMode::Hue => "hue",
        CompositeMode::Saturation => "saturation",
        CompositeMode::Color => "color",
        CompositeMode::Luminosity => "luminosity",
        _ => return None,
    })
}

fn bitmap_to_picture(bitmap: &GlyphBitmap) -> Option<Picture> {
    match &bitmap.pixels {
        BitmapPixels::Png(data) => Some(Picture {
            data: data.as_slice().into(),
            extension: "png",
        }),
        BitmapPixels::Rgba(rgba) => {
            let image = ImageData {
                width: bitmap.width,
                height: bitmap.height,
                bits_per_component: 8,
                model: SampleModel::Rgb,
                alpha: AlphaMode::Premultiplied,
                stride: bitmap.width as usize * 4,
                data: rgba.clone(),
                icc: None,
                dpi: None,
                orientation: 1,
            };
            let png = encode::png(&image).ok()?;
            Some(Picture {
                data: png.into(),
                extension: "png",
            })
        }
        _ => None,
    }
}

fn clean_css_family(font: &Font) -> String {
    let raw = font.family();
    let stripped = match raw.split_once('+') {
        Some((tag, rest)) if tag.len() == 6 && tag.bytes().all(|b| b.is_ascii_uppercase()) => rest,
        _ => raw,
    };
    let clean: String = stripped
        .chars()
        .filter(|c| c.is_alphanumeric() || matches!(c, ' ' | '-' | '_'))
        .collect();
    let fallback = if font.is_monospace() {
        "monospace"
    } else if font.is_serif() {
        "serif"
    } else {
        "sans-serif"
    };
    if clean.is_empty() {
        fallback.to_owned()
    } else {
        format!("{clean}, {fallback}")
    }
}
