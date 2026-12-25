//! Backgrounds, borders, outlines, and shadows. All areas are along the sides of the page.

use std::sync::Arc;

use rupdf_core::{Matrix, Path, Point, Rect};
use rupdf_display::{Event, FillRule, LineCap, StrokeStyle, Tile};

use super::{Painter, interpolation, rect_path};
use crate::html::css::{
    BackgroundBox, BackgroundSize, BorderStyle, CssColor, CssImage, Repeat, Rgba, Shadow, Sides,
    Style,
};
use crate::html::resource::{Graphic, NaturalSize};

/// Steps from nothing to the full color at the edge of a blurred shadow.
const BLUR_STEPS: u8 = 10;

/// Horizontal and vertical radii, clockwise from the top left corner.
type Radii = [(f32, f32); 4];

/// Distance of the control points of a quarter circle from its ends, relative to the radius.
const QUARTER: f32 = 0.552_284_8;

/// Whether a box shows anything besides its content.
pub(super) fn has_decoration(style: &Style, border: &Sides<f32>) -> bool {
    border.width() + border.height() > 0.0
        || style.has_background()
        || !style.box_shadow.is_empty()
        || style.outline_style.is_visible()
}

/// Returns the radii of the corners of a box, made smaller if they do not fit.
pub(super) fn radii(style: &Style, area: Rect) -> Radii {
    let (width, height) = (area.width(), area.height());
    let own = &style.border_radius;
    let corners = [&own.top, &own.right, &own.bottom, &own.left].map(|(x, y)| {
        let (x, y) = (x.resolve(width).max(0.0), y.resolve(height).max(0.0));
        // A corner with one radius of zero is sharp.
        if x > 0.0 && y > 0.0 {
            (x, y)
        } else {
            (0.0, 0.0)
        }
    });
    let [a, b, c, d] = corners;
    let fits = |length: f32, sum: f32| if sum > length { length / sum } else { 1.0 };
    let factor = fits(width, a.0 + b.0)
        .min(fits(width, c.0 + d.0))
        .min(fits(height, a.1 + d.1))
        .min(fits(height, b.1 + c.1));
    corners.map(|(x, y)| (x * factor, y * factor))
}

/// Returns the outline of a box with round corners. `inset` moves its sides inward.
pub(super) fn rounded(area: Rect, radii: &Radii, inset: &Sides<f32>) -> Path {
    let mut path = Path::new();
    add_rounded(&mut path, area, radii, inset);
    path
}

fn add_rounded(path: &mut Path, area: Rect, radii: &Radii, inset: &Sides<f32>) {
    let Rect { x0, y0, x1, y1 } = inner(area, inset);
    let less = |(x, y): (f32, f32), across: f32, down: f32| {
        let (x, y) = (x - across, y - down);
        if x > 0.0 && y > 0.0 {
            (x, y)
        } else {
            (0.0, 0.0)
        }
    };
    let a = less(radii[0], inset.left, inset.top);
    let b = less(radii[1], inset.right, inset.top);
    let c = less(radii[2], inset.right, inset.bottom);
    let d = less(radii[3], inset.left, inset.bottom);
    if [a, b, c, d].iter().all(|radius| radius.0 == 0.0) {
        path.rect(Rect::new(x0, y0, x1, y1));
        return;
    }
    let far = 1.0 - QUARTER;
    let point = Point::new;
    path.move_to(point(x0 + a.0, y0));
    path.line_to(point(x1 - b.0, y0));
    path.curve_to(
        point(x1 - b.0 * far, y0),
        point(x1, y0 + b.1 * far),
        point(x1, y0 + b.1),
    );
    path.line_to(point(x1, y1 - c.1));
    path.curve_to(
        point(x1, y1 - c.1 * far),
        point(x1 - c.0 * far, y1),
        point(x1 - c.0, y1),
    );
    path.line_to(point(x0 + d.0, y1));
    path.curve_to(
        point(x0 + d.0 * far, y1),
        point(x0, y1 - d.1 * far),
        point(x0, y1 - d.1),
    );
    path.line_to(point(x0, y0 + a.1));
    path.curve_to(
        point(x0, y0 + a.1 * far),
        point(x0 + a.0 * far, y0),
        point(x0 + a.0, y0),
    );
    path.close();
}

/// Moves the sides of an area inward, but not past each other.
fn inner(area: Rect, inset: &Sides<f32>) -> Rect {
    let x0 = area.x0 + inset.left;
    let y0 = area.y0 + inset.top;
    Rect::new(
        x0,
        y0,
        (area.x1 - inset.right).max(x0),
        (area.y1 - inset.bottom).max(y0),
    )
}

fn same(value: f32) -> Sides<f32> {
    Sides {
        top: value,
        right: value,
        bottom: value,
        left: value,
    }
}

fn scaled(sides: &Sides<f32>, factor: f32) -> Sides<f32> {
    sides.map(|side| side * factor)
}

/// Repeats the last values of shorter lists of background properties.
fn of_layer<T>(list: &[T], index: usize) -> Option<&T> {
    list.get(index % list.len().max(1))
}

/// Makes a color darker or lighter for borders that look raised or sunk.
fn shaded(color: Rgba, is_dark: bool) -> Rgba {
    let rgb = if is_dark {
        color.rgb.map(|part| part * 0.6)
    } else if color.rgb.iter().all(|part| *part < 0.25) {
        color.rgb.map(|part| part + 0.33)
    } else {
        color.rgb
    };
    Rgba { rgb, ..color }
}

impl Painter<'_> {
    /// Draws everything of a box but its content.
    pub(super) fn decorate(
        &mut self,
        style: &Arc<Style>,
        area: Rect,
        border: &Sides<f32>,
        padding: &Sides<f32>,
        page: Matrix,
    ) {
        if self.is_mask || !(area.width() > 0.0 || area.height() > 0.0) {
            return;
        }
        let radii = radii(style, area);
        for shadow in style.box_shadow.iter().rev().filter(|own| !own.is_inset) {
            self.shadow(shadow, style, area, &radii, page);
        }
        if !style.clips_background_to_text() {
            self.backgrounds(style, area, border, padding, page);
        }
        for shadow in style.box_shadow.iter().rev().filter(|own| own.is_inset) {
            self.inner_shadow(shadow, style, area, &radii, border, page);
        }
        self.borders(style, area, &radii, border, page);
        self.outline(style, area, &radii, page);
    }

    fn shadow(&mut self, shadow: &Shadow, style: &Style, area: Rect, radii: &Radii, page: Matrix) {
        let shape = area.translate(shadow.offset.0, shadow.offset.1);
        let reach = shadow.spread.max(0.0) + shadow.blur + 1.0;
        let around = inner(shape, &same(-reach)).union(inner(area, &same(-1.0)));
        // The shadow does not show through the box.
        let mut outside = rect_path(around);
        add_rounded(&mut outside, area, radii, &Sides::default());
        self.close_structure();
        self.out.push(Event::ClipPath {
            path: Arc::new(outside),
            rule: FillRule::EvenOdd,
            transform: page,
        });
        let color = shadow.color.or_current(style.color);
        for (outset, alpha) in blur(shadow.blur, color.alpha) {
            let by = shadow.spread + outset;
            if shape.width() + 2.0 * by > 0.0 && shape.height() + 2.0 * by > 0.0 {
                let path = rounded(shape, radii, &same(-by));
                self.fill(path, Rgba { alpha, ..color }, page);
            }
        }
        self.out.push(Event::PopClip);
    }

    fn inner_shadow(
        &mut self,
        shadow: &Shadow,
        style: &Style,
        area: Rect,
        radii: &Radii,
        border: &Sides<f32>,
        page: Matrix,
    ) {
        self.clip(rounded(area, radii, border), page);
        let color = shadow.color.or_current(style.color);
        let hole = area.translate(shadow.offset.0, shadow.offset.1);
        for (outset, alpha) in blur(shadow.blur, color.alpha) {
            let by = shadow.spread + outset;
            let mut path = rect_path(inner(area, &same(-1.0)));
            let own = border.map(|side| side + by);
            if hole.width() > own.width() && hole.height() > own.height() {
                add_rounded(&mut path, hole, radii, &own);
            }
            self.fill_with(path, FillRule::EvenOdd, Rgba { alpha, ..color }, page);
        }
        self.unclip();
    }

    /// Draws the background color and images of a box.
    pub(super) fn backgrounds(
        &mut self,
        style: &Arc<Style>,
        area: Rect,
        border: &Sides<f32>,
        padding: &Sides<f32>,
        page: Matrix,
    ) {
        let radii = radii(style, area);
        let inset = |kind: Option<&BackgroundBox>| match kind {
            Some(BackgroundBox::Padding) => *border,
            Some(BackgroundBox::Content) => border.plus(padding),
            _ => Sides::default(),
        };
        let color = style.background_color.or_current(style.color);
        if color.alpha > 0.0 {
            let path = rounded(area, &radii, &inset(style.background_clip.last()));
            self.fill(path, color, page);
        }
        for (index, image) in style.background_image.iter().enumerate().rev() {
            let graphic = match image {
                CssImage::None => continue,
                CssImage::Address(address) => {
                    let Some(graphic) = self.resources.image(address) else {
                        continue;
                    };
                    Some(graphic)
                }
                CssImage::Gradient(_) => None,
            };
            let clip = inset(of_layer(&style.background_clip, index));
            let origin = inner(area, &inset(of_layer(&style.background_origin, index)));
            let natural = graphic
                .as_ref()
                .map_or_else(NaturalSize::default, |graphic| graphic.natural_size());
            let whole = (origin.width(), origin.height());
            let size = of_layer(&style.background_size, index);
            let mut size = background_size(size, natural, whole);
            let position = (
                of_layer(&style.background_position_x, index),
                of_layer(&style.background_position_y, index),
            );
            let repeat = of_layer(&style.background_repeat, index)
                .copied()
                .unwrap_or((Repeat::Tile, Repeat::Tile));
            if repeat.0 == Repeat::Round {
                size.0 = whole.0 / (whole.0 / size.0).round().max(1.0);
            }
            if repeat.1 == Repeat::Round {
                size.1 = whole.1 / (whole.1 / size.1).round().max(1.0);
            }
            if !(size.0 > 0.0 && size.1 > 0.0 && size.0.is_finite() && size.1.is_finite()) {
                continue;
            }
            let x = position.0.map_or(0.0, |x| x.resolve(whole.0 - size.0));
            let y = position.1.map_or(0.0, |y| y.resolve(whole.1 - size.1));
            let shown = inner(area, &clip);
            let across = Tiles::new(
                repeat.0,
                (origin.x0, whole.0),
                x,
                size.0,
                (shown.x0, shown.x1),
            );
            let down = Tiles::new(
                repeat.1,
                (origin.y0, whole.1),
                y,
                size.1,
                (shown.y0, shown.y1),
            );
            let cell = Rect::new(
                across.start,
                down.start,
                across.start + size.0,
                down.start + size.1,
            );
            self.clip(rounded(area, &radii, &clip), page);
            let is_repeated = across.is_repeated || down.is_repeated;
            if is_repeated {
                let end = |tiles: &Tiles, end: f32, size: f32| {
                    if tiles.is_repeated {
                        end
                    } else {
                        tiles.start + size
                    }
                };
                let covered = Rect::new(
                    across.start,
                    down.start,
                    end(&across, shown.x1, size.0),
                    end(&down, shown.y1, size.1),
                );
                self.out.push(Event::BeginTile(Arc::new(Tile {
                    area: covered,
                    cell,
                    x_step: across.step,
                    y_step: down.step,
                    transform: page,
                    id: 0,
                })));
            }
            match (image, graphic) {
                (CssImage::Gradient(gradient), _) => {
                    self.clip(rect_path(cell), page);
                    super::gradient::draw(gradient, style.color, cell, page, &mut self.out);
                    self.unclip();
                }
                (_, Some(graphic)) => {
                    let graphic: &Graphic = &graphic;
                    graphic.draw(&mut self.out, cell, page, interpolation(style));
                }
                _ => {}
            }
            if is_repeated {
                self.out.push(Event::EndTile);
            }
            self.unclip();
        }
    }

    fn borders(
        &mut self,
        style: &Style,
        area: Rect,
        radii: &Radii,
        border: &Sides<f32>,
        page: Matrix,
    ) {
        let side = |width: f32, kind: BorderStyle, color: CssColor| {
            let color = color.or_current(style.color);
            (width, kind, color)
        };
        let (kinds, colors) = (&style.border_style, &style.border_color);
        let sides = [
            side(border.top, kinds.top, colors.top),
            side(border.right, kinds.right, colors.right),
            side(border.bottom, kinds.bottom, colors.bottom),
            side(border.left, kinds.left, colors.left),
        ];
        let is_drawn = |(width, kind, color): &(f32, BorderStyle, Rgba)| {
            *width > 0.0 && kind.is_visible() && color.alpha > 0.0
        };
        let Some(first) = sides.iter().find(|side| is_drawn(side)) else {
            return;
        };
        let is_even = sides
            .iter()
            .all(|side| (side.1, side.2) == (first.1, first.2) && is_drawn(side));
        // A part of the way from the outer to the inner edge.
        let ring = |from: f32, to: f32| {
            let mut path = rounded(area, radii, &scaled(border, from));
            add_rounded(&mut path, area, radii, &scaled(border, to));
            path
        };
        if is_even && matches!(first.1, BorderStyle::Solid | BorderStyle::Double) {
            let parts: &[(f32, f32)] = if first.1 == BorderStyle::Solid {
                &[(0.0, 1.0)]
            } else {
                &[(0.0, 1.0 / 3.0), (2.0 / 3.0, 1.0)]
            };
            for (from, to) in parts {
                self.fill_with(ring(*from, *to), FillRule::EvenOdd, first.2, page);
            }
            return;
        }
        let is_sharp = radii.iter().all(|radius| radius.0 == 0.0);
        for (index, own) in sides.iter().enumerate().filter(|(_, side)| is_drawn(side)) {
            let (width, kind, color) = *own;
            let shape = side_shape(area, radii, border, index);
            // Light comes from the top left.
            let is_lit = index == 0 || index == 3;
            let color = match kind {
                BorderStyle::Inset => shaded(color, is_lit),
                BorderStyle::Outset => shaded(color, !is_lit),
                _ => color,
            };
            match kind {
                BorderStyle::Dotted | BorderStyle::Dashed => {
                    self.clip(shape, page);
                    let half = scaled(border, 0.5);
                    let path = if is_sharp {
                        side_line(inner(area, &half), index)
                    } else {
                        rounded(area, radii, &half)
                    };
                    let length = area.width().max(area.height());
                    self.stroke(path, dashes(kind, width, length), color, page);
                    self.unclip();
                }
                BorderStyle::Double | BorderStyle::Groove | BorderStyle::Ridge => {
                    self.clip(shape, page);
                    if kind == BorderStyle::Double {
                        self.fill_with(ring(0.0, 1.0 / 3.0), FillRule::EvenOdd, color, page);
                        self.fill_with(ring(2.0 / 3.0, 1.0), FillRule::EvenOdd, color, page);
                    } else {
                        let is_dark = (kind == BorderStyle::Groove) == is_lit;
                        let (outer, inner) = (shaded(color, is_dark), shaded(color, !is_dark));
                        self.fill_with(ring(0.0, 0.5), FillRule::EvenOdd, outer, page);
                        self.fill_with(ring(0.5, 1.0), FillRule::EvenOdd, inner, page);
                    }
                    self.unclip();
                }
                _ if is_sharp => self.fill(shape, color, page),
                _ => {
                    self.clip(shape, page);
                    self.fill_with(ring(0.0, 1.0), FillRule::EvenOdd, color, page);
                    self.unclip();
                }
            }
        }
    }

    fn outline(&mut self, style: &Style, area: Rect, radii: &Radii, page: Matrix) {
        let (kind, width) = (style.outline_style, style.outline_width);
        if !kind.is_visible() || width <= 0.0 {
            return;
        }
        let color = style.outline_color.or_current(style.color);
        let near = -style.outline_offset;
        let outer = |by: f32| rounded(area, radii, &same(near - by));
        match kind {
            BorderStyle::Dotted | BorderStyle::Dashed => {
                let length = area.width().max(area.height());
                let path = outer(width / 2.0);
                self.stroke(path, dashes(kind, width, length), color, page);
            }
            _ => {
                let mut path = outer(width);
                add_rounded(&mut path, area, radii, &same(near));
                self.fill_with(path, FillRule::EvenOdd, color, page);
            }
        }
    }

    /// Draws a straight line that fills an area.
    pub(super) fn rule(&mut self, area: Rect, kind: BorderStyle, color: Rgba, page: Matrix) {
        if self.is_mask {
            return;
        }
        let is_flat = area.width() >= area.height();
        let width = area.width().min(area.height());
        match kind {
            BorderStyle::None | BorderStyle::Hidden => {}
            BorderStyle::Double => {
                let third = width / 3.0;
                let (first, second) = if is_flat {
                    (
                        Rect {
                            y1: area.y0 + third,
                            ..area
                        },
                        Rect {
                            y0: area.y1 - third,
                            ..area
                        },
                    )
                } else {
                    (
                        Rect {
                            x1: area.x0 + third,
                            ..area
                        },
                        Rect {
                            x0: area.x1 - third,
                            ..area
                        },
                    )
                };
                self.fill(rect_path(first), color, page);
                self.fill(rect_path(second), color, page);
            }
            BorderStyle::Dotted | BorderStyle::Dashed => {
                let half = width / 2.0;
                let mut path = Path::new();
                let length = if is_flat {
                    path.move_to(Point::new(area.x0, area.y0 + half));
                    path.line_to(Point::new(area.x1, area.y0 + half));
                    area.width()
                } else {
                    path.move_to(Point::new(area.x0 + half, area.y0));
                    path.line_to(Point::new(area.x0 + half, area.y1));
                    area.height()
                };
                self.stroke(path, dashes(kind, width, length), color, page);
            }
            _ => self.fill(rect_path(area), color, page),
        }
    }
}

/// Returns how far each layer of a blurred edge reaches out, and its opacity, so that all of them
/// together have the given one.
fn blur(radius: f32, alpha: f32) -> Vec<(f32, f32)> {
    if radius <= 0.0 || alpha <= 0.0 {
        return vec![(0.0, alpha)];
    }
    // shortcut: the edge is made of steps, which can be seen in large shadows. Use a blur in the
    // renderer once the display list has one.
    let mut below = 0.0_f32;
    (1..=BLUR_STEPS)
        .map(|step| {
            let part = f32::from(step) / f32::from(BLUR_STEPS);
            let total = alpha * part * part * (3.0 - 2.0 * part);
            let own = if below < 1.0 {
                (total - below) / (1.0 - below)
            } else {
                0.0
            };
            below = total;
            (
                radius * (1.0 - 2.0 * part) + radius / f32::from(BLUR_STEPS),
                own,
            )
        })
        .collect()
}

/// Returns the part of a border that belongs to one side: 0 is the top, then clockwise.
fn side_shape(area: Rect, radii: &Radii, border: &Sides<f32>, index: usize) -> Path {
    let Rect { x0, y0, x1, y1 } = area;
    // From an outer corner through the inner one, past the round part.
    let corner = |x: f32, y: f32, across: f32, down: f32, radius: (f32, f32)| {
        let ratio = |radius: f32, width: f32| {
            if width != 0.0 {
                radius / width.abs()
            } else {
                0.0
            }
        };
        let reach = ratio(radius.0, across).max(ratio(radius.1, down)).max(1.0);
        let limit = area.width().min(area.height()) / 2.0;
        let longest = across.abs().max(down.abs()).max(f32::MIN_POSITIVE);
        let reach = reach.min((limit / longest).max(1.0));
        Point::new(x + across * reach, y + down * reach)
    };
    let outer = [(x0, y0), (x1, y0), (x1, y1), (x0, y1)].map(|(x, y)| Point::new(x, y));
    let inner = [
        corner(x0, y0, border.left, border.top, radii[0]),
        corner(x1, y0, -border.right, border.top, radii[1]),
        corner(x1, y1, -border.right, -border.bottom, radii[2]),
        corner(x0, y1, border.left, -border.bottom, radii[3]),
    ];
    let (from, to) = (index % 4, (index + 1) % 4);
    let mut path = Path::new();
    path.move_to(outer[from]);
    path.line_to(outer[to]);
    path.line_to(inner[to]);
    path.line_to(inner[from]);
    path.close();
    path
}

/// Returns the line along one side of an area.
fn side_line(area: Rect, index: usize) -> Path {
    let Rect { x0, y0, x1, y1 } = area;
    let ends = match index {
        0 => [(x0, y0), (x1, y0)],
        1 => [(x1, y0), (x1, y1)],
        2 => [(x0, y1), (x1, y1)],
        _ => [(x0, y0), (x0, y1)],
    };
    let mut path = Path::new();
    path.move_to(Point::new(ends[0].0, ends[0].1));
    path.line_to(Point::new(ends[1].0, ends[1].1));
    path
}

fn dashes(kind: BorderStyle, width: f32, length: f32) -> StrokeStyle {
    // No more dashes than can be seen.
    let unit = width.max(length / 5000.0);
    let (dashes, cap) = if kind == BorderStyle::Dotted {
        ([0.0, unit * 2.0], LineCap::Round)
    } else {
        ([unit * 3.0, unit * 2.0], LineCap::Butt)
    };
    StrokeStyle {
        width,
        start_cap: cap,
        dash_cap: cap,
        end_cap: cap,
        dashes: Arc::from(dashes),
        ..StrokeStyle::default()
    }
}

/// Returns the size of a background image.
fn background_size(
    size: Option<&BackgroundSize>,
    natural: NaturalSize,
    whole: (f32, f32),
) -> (f32, f32) {
    let fitted = |is_cover: bool| {
        let Some(ratio) = natural.ratio else {
            return whole;
        };
        let by_width = (whole.0, whole.0 / ratio);
        let by_height = (whole.1 * ratio, whole.1);
        if (by_width.1 >= whole.1) == is_cover {
            by_width
        } else {
            by_height
        }
    };
    let (width, height) = match size {
        Some(BackgroundSize::Contain) => return fitted(false),
        Some(BackgroundSize::Cover) => return fitted(true),
        Some(BackgroundSize::Size(width, height)) => (
            width.as_ref().map(|width| width.resolve(whole.0)),
            height.as_ref().map(|height| height.resolve(whole.1)),
        ),
        None => (None, None),
    };
    match (width, height, natural.ratio) {
        (Some(width), Some(height), _) => (width, height),
        (Some(width), None, Some(ratio)) => (width, width / ratio),
        (None, Some(height), Some(ratio)) => (height * ratio, height),
        (Some(width), None, None) => (width, natural.height.unwrap_or(whole.1)),
        (None, Some(height), None) => (natural.width.unwrap_or(whole.0), height),
        (None, None, _) => match (natural.width, natural.height) {
            (Some(width), Some(height)) => (width, height),
            _ => fitted(false),
        },
    }
}

/// Where the copies of an image are along one axis.
struct Tiles {
    start: f32,
    step: f32,
    is_repeated: bool,
}

impl Tiles {
    /// `shift` is the position of the image in the area that it is placed in, and `shown` the part
    /// that is painted.
    fn new(
        repeat: Repeat,
        (from, length): (f32, f32),
        shift: f32,
        size: f32,
        shown: (f32, f32),
    ) -> Self {
        let (mut start, mut step) = (from + shift, size);
        match repeat {
            Repeat::Once => {
                return Self {
                    start,
                    step,
                    is_repeated: false,
                };
            }
            Repeat::Space => {
                let count = (length / size + 0.001).floor();
                if count < 2.0 {
                    return Self {
                        start,
                        step,
                        is_repeated: false,
                    };
                }
                start = from;
                step = size + (length - count * size) / (count - 1.0);
            }
            Repeat::Tile | Repeat::Round => {}
        }
        if start > shown.0 {
            start -= ((start - shown.0) / step).ceil() * step;
        } else {
            start += ((shown.0 - start) / step).floor() * step;
        }
        Self {
            start,
            step,
            is_repeated: start + step < shown.1,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn large_radii_shrink_together() {
        let mut style = Style::clone(Style::initial());
        let length = crate::html::css::Length::points;
        style.border_radius = Sides {
            top: (length(30.0), length(30.0)),
            right: (length(30.0), length(30.0)),
            bottom: (length(0.0), length(5.0)),
            left: (length(10.0), length(10.0)),
        };
        let radii = radii(&style, Rect::new(0.0, 0.0, 30.0, 100.0));
        assert_eq!(radii, [(15.0, 15.0), (15.0, 15.0), (0.0, 0.0), (5.0, 5.0)]);
    }

    #[test]
    fn copies_of_an_image_cover_the_box() {
        let tiles = Tiles::new(Repeat::Tile, (10.0, 100.0), 5.0, 30.0, (0.0, 120.0));
        assert_eq!((tiles.start, tiles.step), (-15.0, 30.0));
        assert!(tiles.is_repeated);
        let tiles = Tiles::new(Repeat::Space, (0.0, 100.0), 5.0, 30.0, (0.0, 100.0));
        assert_eq!((tiles.start, tiles.step), (0.0, 35.0));
        let tiles = Tiles::new(Repeat::Once, (0.0, 100.0), 5.0, 30.0, (0.0, 100.0));
        assert!(!tiles.is_repeated);
    }

    #[test]
    fn blurred_layers_add_up() {
        let layers = blur(4.0, 0.5);
        let clear = layers
            .iter()
            .fold(1.0, |rest, (_, alpha)| rest * (1.0 - alpha));
        assert!((clear - 0.5).abs() < 1e-4);
    }
}
