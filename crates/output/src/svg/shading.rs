//! SVG linear and radial gradients, plus rasterization fallback for other shadings.

use std::fmt::Write as _;
use std::sync::Arc;

use rupdf_color::{ColorParams, ColorSpace};
use rupdf_core::number::format_real_f32 as num;
use rupdf_core::{Matrix, Point, Rect};
use rupdf_display::{ColorFunction, DisplayList, Event, Shading, ShadingKind};
use rupdf_render::ImageFilter;

use super::{SvgBuilder, hex_rgb, matrix_attr, matrix_value};
use crate::OutputError;
use crate::picture;

/// Maximum recursive subdivisions when sampling a nonlinear color function.
const MAX_SUBDIVISIONS: u8 = 7;
/// Maximum RGB channel difference tolerated before inserting a midpoint stop.
const STOP_TOLERANCE: f32 = 1.5;

impl SvgBuilder {
    /// Writes a shading as a native SVG gradient when possible, or as a rasterized image.
    pub(super) fn fill_shading(
        &mut self,
        shading: &Arc<Shading>,
        transform: Matrix,
        alpha: f32,
        params: ColorParams,
    ) -> Result<(), OutputError> {
        if alpha <= 0.0 {
            return Ok(());
        }
        let full = shading.matrix.concat(transform);
        let target = self.shading_rect(shading);
        if target.is_empty() {
            return Ok(());
        }
        match &shading.kind {
            ShadingKind::Axial {
                start,
                end,
                domain,
                extend_start,
                extend_end,
                color,
            } => self.write_linear_gradient(
                shading,
                full,
                target,
                alpha,
                params,
                (*start, *end),
                *domain,
                (*extend_start, *extend_end),
                color.as_ref(),
            ),
            ShadingKind::Radial {
                start,
                start_radius,
                end,
                end_radius,
                domain,
                extend_start,
                extend_end,
                color,
            } => {
                if let Some(radial) = classify_radial(
                    *start,
                    *start_radius,
                    *end,
                    *end_radius,
                    *extend_start,
                    *extend_end,
                ) {
                    self.write_radial_gradient(
                        shading,
                        full,
                        target,
                        alpha,
                        params,
                        radial,
                        *domain,
                        color.as_ref(),
                    )
                } else {
                    self.rasterize_shading(shading, transform, alpha, params)
                }
            }
            ShadingKind::Function { .. } | ShadingKind::Mesh(_) => {
                self.rasterize_shading(shading, transform, alpha, params)
            }
        }
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "gradient parameters from shading"
    )]
    fn write_linear_gradient(
        &mut self,
        shading: &Shading,
        full: Matrix,
        target: Rect,
        alpha: f32,
        params: ColorParams,
        (start, end): (Point, Point),
        domain: [f32; 2],
        (extend_start, extend_end): (bool, bool),
        color: &dyn ColorFunction,
    ) -> Result<(), OutputError> {
        self.write_shading_background(shading, full, target, alpha, params);
        let stops = self.sample_stops(&shading.space, params, domain, color, false);
        if stops.is_empty() {
            return Ok(());
        }
        let rect_transform = if shading.bbox.is_some() {
            full
        } else {
            Matrix::IDENTITY
        };
        if (end.x - start.x).hypot(end.y - start.y) <= 1e-6 {
            if extend_start || extend_end {
                let rgb = if extend_end {
                    stops.last().map_or([0; 3], |s| s.1)
                } else {
                    stops[0].1
                };
                self.write_solid_rect(target, rect_transform, &hex_rgb(rgb), alpha);
            }
            return Ok(());
        }
        let id = self.alloc_id("gr");
        let mut def = format!(
            "<linearGradient id=\"{id}\" gradientUnits=\"userSpaceOnUse\" \
             x1=\"{}\" y1=\"{}\" x2=\"{}\" y2=\"{}\"",
            num(start.x),
            num(start.y),
            num(end.x),
            num(end.y),
        );
        if full != Matrix::IDENTITY && shading.bbox.is_none() {
            let _ = write!(def, " gradientTransform=\"{}\"", matrix_value(full));
        }
        def.push('>');
        write_gradient_stops(&mut def, &stops, extend_start, extend_end);
        def.push_str("</linearGradient>");
        self.push_def(def);

        self.write_filled_rect(target, rect_transform, &format!("url(#{id})"), alpha);
        Ok(())
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "gradient parameters from shading"
    )]
    fn write_radial_gradient(
        &mut self,
        shading: &Shading,
        full: Matrix,
        target: Rect,
        alpha: f32,
        params: ColorParams,
        radial: NestedRadial,
        domain: [f32; 2],
        color: &dyn ColorFunction,
    ) -> Result<(), OutputError> {
        self.write_shading_background(shading, full, target, alpha, params);
        let stops = self.sample_stops(&shading.space, params, domain, color, radial.reversed);
        if stops.is_empty() {
            return Ok(());
        }
        let id = self.alloc_id("gr");
        let mut def = format!(
            "<radialGradient id=\"{id}\" gradientUnits=\"userSpaceOnUse\" \
             cx=\"{}\" cy=\"{}\" r=\"{}\" fx=\"{}\" fy=\"{}\"",
            num(radial.outer.x),
            num(radial.outer.y),
            num(radial.outer_radius),
            num(radial.inner.x),
            num(radial.inner.y),
        );
        if radial.inner_radius > 0.0 {
            let _ = write!(def, " fr=\"{}\"", num(radial.inner_radius));
        }
        if full != Matrix::IDENTITY && shading.bbox.is_none() {
            let _ = write!(def, " gradientTransform=\"{}\"", matrix_value(full));
        }
        def.push('>');
        write_gradient_stops(&mut def, &stops, radial.extend_inner, radial.extend_outer);
        def.push_str("</radialGradient>");
        self.push_def(def);

        let rect_transform = if shading.bbox.is_some() {
            full
        } else {
            Matrix::IDENTITY
        };
        self.write_filled_rect(target, rect_transform, &format!("url(#{id})"), alpha);
        Ok(())
    }

    /// Rasterizes shadings that SVG cannot express natively (Function, Mesh, non-nested Radial).
    fn rasterize_shading(
        &mut self,
        shading: &Arc<Shading>,
        transform: Matrix,
        alpha: f32,
        params: ColorParams,
    ) -> Result<(), OutputError> {
        let visible = self.visible_bounds();
        if visible.is_empty() || visible.is_infinite() {
            return Ok(());
        }
        let mut list = DisplayList::builder(visible);
        list.push(Event::SetDefaultColorSpaces(Arc::new(
            self.defaults.clone(),
        )));
        list.push(Event::FillShading {
            shading: Arc::clone(shading),
            transform,
            alpha,
            params,
        });
        let scale = self.options.resolution / 72.0;
        let (picture, covered) =
            picture::draw(&list.finish(), scale, ImageFilter::Linear, &self.context)?;
        if !covered.is_empty() {
            self.write_image_rect(&picture, covered, 1.0, false);
        }
        Ok(())
    }

    /// Returns the rectangle to paint: `shading.bbox` (in shading space) or the visible page area.
    fn shading_rect(&self, shading: &Shading) -> Rect {
        if let Some(bbox) = shading.bbox {
            return bbox;
        }
        self.visible_bounds()
    }

    fn write_shading_background(
        &mut self,
        shading: &Shading,
        full: Matrix,
        target: Rect,
        alpha: f32,
        params: ColorParams,
    ) {
        let Some(bg) = &shading.background else {
            return;
        };
        let color = self.color_hex(&shading.space, bg, params);
        let rect_transform = if shading.bbox.is_some() {
            full
        } else {
            Matrix::IDENTITY
        };
        self.write_solid_rect(target, rect_transform, &color, alpha);
    }

    fn write_solid_rect(&mut self, rect: Rect, transform: Matrix, color: &str, alpha: f32) {
        self.write_filled_rect(rect, transform, color, alpha);
    }

    fn write_filled_rect(&mut self, rect: Rect, transform: Matrix, fill: &str, alpha: f32) {
        let mut out = format!(
            "<rect x=\"{}\" y=\"{}\" width=\"{}\" height=\"{}\" fill=\"{fill}\"",
            num(rect.x0),
            num(rect.y0),
            num(rect.width()),
            num(rect.height()),
        );
        if alpha < 1.0 {
            let _ = write!(out, " fill-opacity=\"{}\"", num(alpha.clamp(0.0, 1.0)));
        }
        out.push_str(&matrix_attr(transform));
        out.push_str("/>\n");
        self.push_body(&out);
    }

    /// Adaptively samples a 1-D shading color function into sRGB gradient stops.
    fn sample_stops(
        &self,
        space: &ColorSpace,
        params: ColorParams,
        domain: [f32; 2],
        color: &dyn ColorFunction,
        reverse: bool,
    ) -> Vec<(f32, [u8; 3])> {
        let resolved = self.defaults.resolve(space);
        let Ok(converter) = self
            .converters
            .converter(&resolved, &ColorSpace::device_rgb(), params)
        else {
            return Vec::new();
        };
        let components = resolved.components().max(1);
        let eval = |u: f32| -> [f32; 3] {
            let t = if reverse { 1.0 - u } else { u };
            let input = domain[0] + (domain[1] - domain[0]) * t;
            let mut raw = vec![0.0; components];
            color.eval(&[input], &mut raw);
            let mut rgb = [0.0; 3];
            converter.convert(&raw, &mut rgb);
            rgb.map(|c| c.clamp(0.0, 1.0) * 255.0)
        };
        let mut raw_stops = Vec::new();
        let c0 = eval(0.0);
        let c1 = eval(1.0);
        raw_stops.push((0.0_f32, c0));
        subdivide(&eval, (0.0, c0), (1.0, c1), 0, &mut raw_stops);
        raw_stops.push((1.0_f32, c1));
        raw_stops
            .into_iter()
            .map(|(offset, rgb)| {
                (
                    offset,
                    [
                        rgb[0].round() as u8,
                        rgb[1].round() as u8,
                        rgb[2].round() as u8,
                    ],
                )
            })
            .collect()
    }
}

/// Inserts midpoint stops wherever the color function deviates from linear interpolation.
fn subdivide(
    eval: &impl Fn(f32) -> [f32; 3],
    (t0, c0): (f32, [f32; 3]),
    (t1, c1): (f32, [f32; 3]),
    depth: u8,
    out: &mut Vec<(f32, [f32; 3])>,
) {
    if depth >= MAX_SUBDIVISIONS {
        return;
    }
    let mid = f32::midpoint(t0, t1);
    let cm = eval(mid);
    let linear = [
        f32::midpoint(c0[0], c1[0]),
        f32::midpoint(c0[1], c1[1]),
        f32::midpoint(c0[2], c1[2]),
    ];
    let max_diff = (cm[0] - linear[0])
        .abs()
        .max((cm[1] - linear[1]).abs())
        .max((cm[2] - linear[2]).abs());
    // Also probe quarter points at depth 0 so symmetric nonlinear curves (like parabolas) refine.
    let needs_split = max_diff > STOP_TOLERANCE
        || (depth == 0 && {
            let q1 = eval(t0 + (t1 - t0) * 0.25);
            let l1 = [
                c0[0] * 0.75 + c1[0] * 0.25,
                c0[1] * 0.75 + c1[1] * 0.25,
                c0[2] * 0.75 + c1[2] * 0.25,
            ];
            (q1[0] - l1[0])
                .abs()
                .max((q1[1] - l1[1]).abs())
                .max((q1[2] - l1[2]).abs())
                > STOP_TOLERANCE
        });
    if needs_split {
        subdivide(eval, (t0, c0), (mid, cm), depth + 1, out);
        out.push((mid, cm));
        subdivide(eval, (mid, cm), (t1, c1), depth + 1, out);
    }
}

fn write_gradient_stops(
    def: &mut String,
    stops: &[(f32, [u8; 3])],
    extend_start: bool,
    extend_end: bool,
) {
    if !extend_start && let Some(&(_, rgb)) = stops.first() {
        let _ = write!(
            def,
            "<stop offset=\"0\" stop-color=\"{}\" stop-opacity=\"0\"/>",
            hex_rgb(rgb)
        );
    }
    for &(offset, rgb) in stops {
        let _ = write!(
            def,
            "<stop offset=\"{}\" stop-color=\"{}\"/>",
            num(offset),
            hex_rgb(rgb)
        );
    }
    if !extend_end && let Some(&(_, rgb)) = stops.last() {
        let _ = write!(
            def,
            "<stop offset=\"1\" stop-color=\"{}\" stop-opacity=\"0\"/>",
            hex_rgb(rgb)
        );
    }
}

/// A PDF radial shading whose two circles are nested and thus expressible as an SVG `<radialGradient>`.
#[derive(Debug, Clone, Copy)]
struct NestedRadial {
    inner: Point,
    inner_radius: f32,
    outer: Point,
    outer_radius: f32,
    extend_inner: bool,
    extend_outer: bool,
    reversed: bool,
}

fn classify_radial(
    start: Point,
    start_radius: f32,
    end: Point,
    end_radius: f32,
    extend_start: bool,
    extend_end: bool,
) -> Option<NestedRadial> {
    if start_radius < 0.0 || end_radius < 0.0 {
        return None;
    }
    let dist = (end.x - start.x).hypot(end.y - start.y);
    if !dist.is_finite() {
        return None;
    }
    if end_radius > 0.0 && dist + start_radius <= end_radius + 1e-3 {
        Some(NestedRadial {
            inner: start,
            inner_radius: start_radius,
            outer: end,
            outer_radius: end_radius,
            extend_inner: extend_start,
            extend_outer: extend_end,
            reversed: false,
        })
    } else if start_radius > 0.0 && dist + end_radius <= start_radius + 1e-3 {
        Some(NestedRadial {
            inner: end,
            inner_radius: end_radius,
            outer: start,
            outer_radius: start_radius,
            extend_inner: extend_end,
            extend_outer: extend_start,
            reversed: true,
        })
    } else {
        None
    }
}
