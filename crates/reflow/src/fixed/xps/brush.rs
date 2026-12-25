//! Brushes: solid colors, gradients, images, and drawings.

use std::sync::Arc;

use rupdf_core::xml::Node;
use rupdf_core::{Cancelled, Matrix, Point, Rect};
use rupdf_display::{Event, FillRule, Interpolation, Paint, Tile};

use super::color::to_rgb;
use super::drawing::{Effects, Painter, State};
use super::markup::{Place, Resource, Value, elements, property_element};
use super::shapes::{matrix, number, point};
use crate::fixed::geometry::{numbers, rect_path};
use crate::fixed::gradient::{Gradient, Line, Mixing, Spread, Stop};
use crate::fixed::picture::Picture;
use crate::fixed::uri;

/// What to paint with.
pub(super) enum Brush {
    Solid(Paint),
    /// A brush whose color depends on the position.
    Area(Resource),
    Nothing,
}

impl Painter<'_> {
    /// Reads the value of a property that takes a brush.
    pub(super) fn brush(&self, value: Value<'_>, place: &Place) -> Brush {
        let color = |text: &str, place: &Place| {
            self.assets
                .color(text, &place.part)
                .map_or(Brush::Nothing, Brush::Solid)
        };
        match value {
            Value::Text(text) => color(text, place),
            Value::Missing(key) => {
                self.warn(place, &format!("resource {key:?} does not exist"));
                Brush::Nothing
            }
            Value::Element(resource) => {
                let Some(node) = resource.node() else {
                    return Brush::Nothing;
                };
                if !node.matches("SolidColorBrush") {
                    return Brush::Area(resource);
                }
                match color(node.attr("Color").unwrap_or_default(), &resource.place) {
                    Brush::Solid(paint) => {
                        let alpha = paint.alpha * brush_opacity(node);
                        Brush::Solid(paint.with_alpha(alpha))
                    }
                    other => other,
                }
            }
        }
    }

    /// Paints a shape: directly if the brush is solid, else as an area behind a clip.
    pub(super) fn paint(
        &mut self,
        brush: &Brush,
        area: Rect,
        effects: &Effects,
        clip: Event,
        solid: impl FnOnce(Paint) -> Event,
    ) -> Result<(), Cancelled> {
        let (state, alpha) = (effects.state, effects.alpha);
        match brush {
            Brush::Nothing => {}
            Brush::Solid(paint) => {
                let alpha = paint.alpha * alpha;
                if alpha > 0.0 {
                    self.out.push(solid(paint.clone().with_alpha(alpha)));
                }
            }
            Brush::Area(resource) => {
                let area = area.intersect(state.clip);
                if area.is_empty() {
                    return Ok(());
                }
                self.out.push(clip);
                self.in_brush(|painter| painter.fill_area(resource, state, area, alpha))?;
                self.out.push(Event::PopClip);
            }
        }
        Ok(())
    }

    /// Fills an area of the page, given in page space.
    pub(super) fn fill_area(
        &mut self,
        brush: &Resource,
        mut state: State,
        area: Rect,
        alpha: f32,
    ) -> Result<(), Cancelled> {
        let Some(node) = brush.node() else {
            return Ok(());
        };
        let place = &brush.place;
        state.clip = state.clip.intersect(area);
        let alpha = alpha * brush_opacity(node);
        if let Some(matrix) = place.property(node, "Transform").and_then(matrix) {
            state.transform = matrix.concat(state.transform);
        }
        match node.local_name() {
            "LinearGradientBrush" => {
                let ends = (point(node, "StartPoint"), point(node, "EndPoint"));
                let (Some(start), Some(end)) = ends else {
                    self.warn(place, "gradient without ends");
                    return Ok(());
                };
                self.gradient(node, place, Line::Linear { start, end })
                    .paint(&mut self.out, state.transform, area, alpha);
            }
            "RadialGradientBrush" => {
                let center = point(node, "Center");
                let radii = (number(node, "RadiusX"), number(node, "RadiusY"));
                let (Some(center), (Some(rx), Some(ry))) = (center, radii) else {
                    self.warn(place, "gradient without center or radius");
                    return Ok(());
                };
                let origin = point(node, "GradientOrigin").unwrap_or(center);
                // An ellipse without area shows the last color everywhere.
                let (rx, ry) = (rx.abs().max(1e-6), ry.abs().max(1e-6));
                let to_circle = |point: Point| Point::new(point.x / rx, point.y / ry);
                let line = Line::Radial {
                    start: to_circle(origin),
                    start_radius: 0.0,
                    end: to_circle(center),
                    end_radius: 1.0,
                };
                let transform = Matrix::scale(rx, ry).concat(state.transform);
                self.gradient(node, place, line)
                    .paint(&mut self.out, transform, area, alpha);
            }
            "ImageBrush" => {
                if let Some(picture) = self.image_source(node, place) {
                    self.tiled(node, place, state, |painter, state| {
                        let ((width, height), (across, down)) = (picture.size(), picture.dpi());
                        let size = Rect::new(0.0, 0.0, width * 96.0 / across, height * 96.0 / down);
                        painter.out.push(picture.event(
                            size,
                            state.transform,
                            alpha,
                            Interpolation::Automatic,
                        ));
                        Ok(())
                    })?;
                }
            }
            "VisualBrush" => {
                let Some(Value::Element(visual)) = place.property(node, "Visual") else {
                    self.warn(place, "brush without a visual");
                    return Ok(());
                };
                let is_group = alpha < 1.0;
                if is_group {
                    self.begin_group(state.clip, alpha);
                }
                self.tiled(node, place, state, |painter, state| {
                    visual
                        .node()
                        .map_or(Ok(()), |node| painter.visual(node, &visual.place, state))
                })?;
                if is_group {
                    self.out.push(Event::EndGroup);
                }
            }
            name => self.warn(place, &format!("unknown brush {name}")),
        }
        Ok(())
    }

    fn gradient(&self, node: Node<'_>, place: &Place, line: Line) -> Gradient {
        let mut stops: Vec<Stop> = property_element(node, "GradientStops")
            .map(elements)
            .unwrap_or_default()
            .into_iter()
            .filter_map(|stop| {
                let paint = self.assets.color(stop.attr("Color")?, &place.part)?;
                Some(Stop {
                    offset: number(stop, "Offset").unwrap_or(0.0),
                    color: to_rgb(&paint),
                    alpha: paint.alpha,
                })
            })
            .collect();
        stops.sort_by(|a, b| a.offset.total_cmp(&b.offset));
        let spread = match node.attr("SpreadMethod") {
            Some("Repeat") => Spread::Repeat,
            Some("Reflect") => Spread::Reflect,
            _ => Spread::Pad,
        };
        let mixing = match node.attr("ColorInterpolationMode") {
            Some("ScRgbLinearInterpolation") => Mixing::Linear,
            _ => Mixing::Srgb,
        };
        Gradient::new(line, spread, mixing, stops)
    }

    /// Loads the image of a brush, which may name a color profile as well.
    fn image_source(&self, node: Node<'_>, place: &Place) -> Option<Picture> {
        let source = node.attr("ImageSource")?.trim();
        let converted = source
            .strip_prefix("{ColorConvertedBitmap")
            .and_then(|parts| parts.strip_suffix('}'));
        let (image, profile) = match converted {
            Some(parts) => {
                let mut parts = parts.split_whitespace();
                (parts.next()?, parts.next())
            }
            None => (source, None),
        };
        let Some(image) = uri::resolve(&place.part, image) else {
            self.warn(place, "images outside the package are left out");
            return None;
        };
        let profile = profile.and_then(|profile| uri::resolve(&place.part, profile));
        let picture = self.assets.picture(&image, profile.as_deref())?;
        Some(picture.into_stored())
    }

    /// Draws the content of a brush into its viewport, and repeats it if asked to.
    fn tiled(
        &mut self,
        node: Node<'_>,
        place: &Place,
        state: State,
        mut draw: impl FnMut(&mut Self, State) -> Result<(), Cancelled>,
    ) -> Result<(), Cancelled> {
        let (viewbox, viewport) = (rect(node, "Viewbox"), rect(node, "Viewport"));
        let (Some(viewbox), Some(viewport)) = (viewbox, viewport) else {
            self.warn(place, "brush without viewbox or viewport");
            return Ok(());
        };
        let Some(inverse) = state.transform.invert() else {
            return Ok(());
        };
        if viewbox.is_empty() || viewport.is_empty() {
            return Ok(());
        }
        let content = Matrix::translate(-viewbox.x0, -viewbox.y0)
            .concat(Matrix::scale(
                viewport.width() / viewbox.width(),
                viewport.height() / viewbox.height(),
            ))
            .concat(Matrix::translate(viewport.x0, viewport.y0));
        let inside = |copy: Matrix, area: Rect| State {
            transform: content.concat(copy).concat(state.transform),
            clip: state.transform.transform_rect(area),
        };
        let area = inverse.transform_rect(state.clip);
        let mode = node.attr("TileMode").unwrap_or("None");
        let clip = |area| Event::ClipPath {
            path: Arc::new(rect_path(area)),
            rule: FillRule::NonZero,
            transform: state.transform,
        };
        // Rounding must not turn one image into a pattern.
        let needed = area.inset(area.width() * 1e-4, area.height() * 1e-4);
        if mode == "None" || viewport.contains_rect(needed) {
            self.out.push(clip(viewport));
            let mut state_inside = inside(Matrix::IDENTITY, viewport);
            state_inside.clip = state_inside.clip.intersect(state.clip);
            draw(self, state_inside)?;
            self.out.push(Event::PopClip);
            return Ok(());
        }
        let flips_x = matches!(mode, "FlipX" | "FlipXY");
        let flips_y = matches!(mode, "FlipY" | "FlipXY");
        let columns = if flips_x { 2.0 } else { 1.0 };
        let rows = if flips_y { 2.0 } else { 1.0 };
        let cell = Rect::new(
            viewport.x0,
            viewport.y0,
            viewport.x0 + viewport.width() * columns,
            viewport.y0 + viewport.height() * rows,
        );
        self.out.push(Event::BeginTile(Arc::new(Tile {
            area,
            cell,
            x_step: cell.width(),
            y_step: cell.height(),
            transform: state.transform,
            id: 0,
        })));
        let mirror_x = Matrix::new(-1.0, 0.0, 0.0, 1.0, 2.0 * viewport.x1, 0.0);
        let mirror_y = Matrix::new(1.0, 0.0, 0.0, -1.0, 0.0, 2.0 * viewport.y1);
        let copies = [
            (true, Matrix::IDENTITY),
            (flips_x, mirror_x),
            (flips_y, mirror_y),
            (flips_x && flips_y, mirror_x.concat(mirror_y)),
        ];
        for (is_used, copy) in copies {
            if !is_used {
                continue;
            }
            let part = copy.transform_rect(viewport);
            // The renderer clips whole cells, but copies in one cell must not overlap.
            let is_flipped = flips_x || flips_y;
            if is_flipped {
                self.out.push(clip(part));
            }
            draw(self, inside(copy, part))?;
            if is_flipped {
                self.out.push(Event::PopClip);
            }
        }
        self.out.push(Event::EndTile);
        Ok(())
    }
}

fn brush_opacity(node: Node<'_>) -> f32 {
    number(node, "Opacity").unwrap_or(1.0).clamp(0.0, 1.0)
}

/// Reads a rectangle from its corner and size.
fn rect(node: Node<'_>, name: &str) -> Option<Rect> {
    match *numbers(node.attr(name)?) {
        [x, y, width, height] => Some(Rect::new(x, y, x + width, y + height)),
        _ => None,
    }
}
