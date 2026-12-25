//! Expanding strokes to filled outline paths when PDF lacks a stroke feature.
//!
//! PDF supports only uniform butt, round, and square caps and miter, round, and bevel joins.
//! Triangle caps, miter-clip joins, distinct start/dash/end caps, and stroke clipping
//! (`ClipStrokePath`) are converted into closed filled outlines with non-zero winding.

use std::f32::consts::FRAC_PI_2;

use rupdf_core::{Path, PathSegment, Point};
use rupdf_display::{LineCap, LineJoin, StrokeStyle};

/// Maximum de Casteljau subdivision depth when flattening curves.
const MAX_FLATTEN_DEPTH: u8 = 10;

/// Maximum flattened segments produced for one stroke to guard against hostile input.
const MAX_SEGMENTS: usize = 250_000;

/// Maximum dashes generated along one subpath.
const MAX_DASHES: usize = 100_000;

/// Minimum segment length treated as non-degenerate.
const EPS: f32 = 1e-5;

/// Returns `true` when PDF's native stroke operators cannot represent `style` faithfully.
#[must_use]
pub(super) fn needs_expansion(style: &StrokeStyle) -> bool {
    if style.join == LineJoin::MiterClip {
        return true;
    }
    if matches!(style.start_cap, LineCap::Triangle)
        || matches!(style.end_cap, LineCap::Triangle)
        || (!style.dashes.is_empty() && matches!(style.dash_cap, LineCap::Triangle))
    {
        return true;
    }
    if style.start_cap != style.end_cap {
        return true;
    }
    !style.dashes.is_empty() && style.dash_cap != style.start_cap
}

/// Expands stroking `path` with `style` into a filled path using the non-zero winding rule.
#[must_use]
pub(super) fn expand_stroke(path: &Path, style: &StrokeStyle) -> Path {
    let half = (style.width.abs() * 0.5).max(0.0);
    if half == 0.0 || path.is_empty() {
        return Path::new();
    }
    let flatness = (half * 0.1).clamp(0.05, 0.5);
    let subpaths = flatten_path(path, flatness);
    let dashed = apply_dashes(&subpaths, style);

    let mut out = Path::new();
    let miter_limit = if style.miter_limit.is_finite() && style.miter_limit >= 1.0 {
        style.miter_limit
    } else {
        1.0
    };
    for subpath in &dashed {
        stroke_subpath(&mut out, subpath, half, style.join, miter_limit);
    }
    out
}

#[derive(Debug, Clone)]
struct Polyline {
    points: Vec<Point>,
    closed: bool,
    start_cap: LineCap,
    end_cap: LineCap,
}

fn flatten_path(path: &Path, flatness: f32) -> Vec<Polyline> {
    let mut result = Vec::new();
    let mut current: Option<Vec<Point>> = None;
    let mut start = Point::new(0.0, 0.0);
    let mut total = 0usize;

    for segment in path.segments() {
        if total >= MAX_SEGMENTS {
            break;
        }
        match *segment {
            PathSegment::MoveTo(p) => {
                if let Some(points) = current.take()
                    && !points.is_empty()
                {
                    result.push(Polyline {
                        points,
                        closed: false,
                        start_cap: LineCap::Butt,
                        end_cap: LineCap::Butt,
                    });
                }
                start = p;
                current = Some(vec![p]);
            }
            PathSegment::LineTo(p) => {
                let pts = current.get_or_insert_with(|| vec![p]);
                push_distinct(pts, p);
                total += 1;
            }
            PathSegment::CurveTo(c1, c2, end) => {
                let pts = current.get_or_insert_with(|| vec![c1]);
                let p0 = pts.last().copied().unwrap_or(c1);
                flatten_cubic(p0, c1, c2, end, flatness, 0, pts, &mut total);
            }
            PathSegment::Close => {
                if let Some(mut points) = current.take()
                    && !points.is_empty()
                {
                    // Drop duplicate closing vertex if it coincides with start.
                    if points.len() > 1 && dist(points[0], *points.last().unwrap_or(&start)) <= EPS
                    {
                        points.pop();
                    }
                    result.push(Polyline {
                        points,
                        closed: true,
                        start_cap: LineCap::Butt,
                        end_cap: LineCap::Butt,
                    });
                }
                current = Some(vec![start]);
            }
        }
    }
    if let Some(points) = current
        && !points.is_empty()
    {
        result.push(Polyline {
            points,
            closed: false,
            start_cap: LineCap::Butt,
            end_cap: LineCap::Butt,
        });
    }
    result
}

fn push_distinct(points: &mut Vec<Point>, p: Point) {
    if points.last().is_none_or(|&last| dist(last, p) > EPS) {
        points.push(p);
    }
}

#[allow(clippy::too_many_arguments)]
fn flatten_cubic(
    p0: Point,
    p1: Point,
    p2: Point,
    p3: Point,
    flatness: f32,
    depth: u8,
    out: &mut Vec<Point>,
    total: &mut usize,
) {
    if *total >= MAX_SEGMENTS {
        return;
    }
    if depth >= MAX_FLATTEN_DEPTH || is_flat(p0, p1, p2, p3, flatness) {
        push_distinct(out, p3);
        *total += 1;
        return;
    }
    let m01 = midpoint(p0, p1);
    let m12 = midpoint(p1, p2);
    let m23 = midpoint(p2, p3);
    let m012 = midpoint(m01, m12);
    let m123 = midpoint(m12, m23);
    let mid = midpoint(m012, m123);
    flatten_cubic(p0, m01, m012, mid, flatness, depth + 1, out, total);
    flatten_cubic(mid, m123, m23, p3, flatness, depth + 1, out, total);
}

fn is_flat(p0: Point, p1: Point, p2: Point, p3: Point, flatness: f32) -> bool {
    let ux = (3.0 * p1.x - 2.0 * p0.x - p3.x).abs();
    let uy = (3.0 * p1.y - 2.0 * p0.y - p3.y).abs();
    let vx = (3.0 * p2.x - 2.0 * p3.x - p0.x).abs();
    let vy = (3.0 * p2.y - 2.0 * p3.y - p0.y).abs();
    let bound = ux.max(vx).hypot(uy.max(vy));
    bound <= 16.0 * flatness
}

fn apply_dashes(subpaths: &[Polyline], style: &StrokeStyle) -> Vec<Polyline> {
    let raw_pattern: Vec<f32> = style
        .dashes
        .iter()
        .copied()
        .filter(|d| d.is_finite() && *d >= 0.0)
        .collect();
    let sum: f32 = raw_pattern.iter().sum();
    if raw_pattern.is_empty() || sum <= EPS {
        return subpaths
            .iter()
            .map(|sub| Polyline {
                points: sub.points.clone(),
                closed: sub.closed,
                start_cap: style.start_cap,
                end_cap: style.end_cap,
            })
            .collect();
    }
    // Odd-length dash arrays repeat twice so on/off pairs align.
    let pattern: Vec<f32> = if raw_pattern.len() % 2 == 1 {
        raw_pattern
            .iter()
            .chain(raw_pattern.iter())
            .copied()
            .collect()
    } else {
        raw_pattern
    };
    let cycle: f32 = pattern.iter().sum();
    let mut phase = style.dash_phase.rem_euclid(cycle);
    let mut start_idx = 0usize;
    while start_idx + 1 < pattern.len() && phase >= pattern[start_idx] {
        phase -= pattern[start_idx];
        start_idx += 1;
    }

    let mut out = Vec::new();
    for sub in subpaths {
        if sub.points.len() < 2 {
            if sub.points.len() == 1 && start_idx % 2 == 0 {
                out.push(Polyline {
                    points: sub.points.clone(),
                    closed: false,
                    start_cap: style.start_cap,
                    end_cap: style.end_cap,
                });
            }
            continue;
        }
        let mut idx = start_idx;
        let mut rem = (pattern[idx] - phase).max(0.0);
        let mut on = idx % 2 == 0;
        let mut cur: Option<Polyline> = on.then(|| Polyline {
            points: vec![sub.points[0]],
            closed: false,
            start_cap: if sub.closed {
                style.dash_cap
            } else {
                style.start_cap
            },
            end_cap: style.dash_cap,
        });
        let seg_count = if sub.closed {
            sub.points.len()
        } else {
            sub.points.len() - 1
        };
        let mut dashes_made = 0usize;
        for seg in 0..seg_count {
            let a = sub.points[seg];
            let b = sub.points[(seg + 1) % sub.points.len()];
            let seg_len = dist(a, b);
            if seg_len <= EPS {
                continue;
            }
            let mut walked = 0.0_f32;
            while walked < seg_len && dashes_made < MAX_DASHES {
                let step = rem.min(seg_len - walked);
                let next_walked = walked + step;
                let t = (next_walked / seg_len).clamp(0.0, 1.0);
                let pt = lerp(a, b, t);
                if on && let Some(poly) = cur.as_mut() {
                    push_distinct(&mut poly.points, pt);
                }
                walked = next_walked;
                rem -= step;
                if rem <= EPS {
                    if on && let Some(poly) = cur.take() {
                        out.push(poly);
                        dashes_made += 1;
                    }
                    idx = (idx + 1) % pattern.len();
                    rem = pattern[idx];
                    on = idx % 2 == 0;
                    if on && walked < seg_len {
                        cur = Some(Polyline {
                            points: vec![pt],
                            closed: false,
                            start_cap: style.dash_cap,
                            end_cap: style.dash_cap,
                        });
                    }
                }
            }
        }
        if let Some(mut poly) = cur {
            if !sub.closed {
                poly.end_cap = style.end_cap;
            }
            out.push(poly);
        }
    }
    out
}

fn stroke_subpath(out: &mut Path, poly: &Polyline, half: f32, join: LineJoin, miter_limit: f32) {
    let pts = &poly.points;
    if pts.is_empty() {
        return;
    }
    if pts.len() == 1 {
        // Zero-length subpath renders a dot cap for round/square/triangle caps.
        draw_dot_cap(out, pts[0], half, poly.start_cap, poly.end_cap);
        return;
    }
    if poly.closed && pts.len() >= 3 {
        stroke_closed(out, pts, half, join, miter_limit);
        return;
    }
    stroke_open(
        out,
        pts,
        half,
        poly.start_cap,
        poly.end_cap,
        join,
        miter_limit,
    );
}

fn draw_dot_cap(out: &mut Path, p: Point, half: f32, start: LineCap, end: LineCap) {
    let dir = Point::new(1.0, 0.0);
    let n = Point::new(0.0, 1.0);
    if matches!(start, LineCap::Butt) && matches!(end, LineCap::Butt) {
        return;
    }
    let left = add(p, scale(n, half));
    out.move_to(left);
    append_cap(out, p, dir, n, half, end);
    append_cap(out, p, neg(dir), neg(n), half, start);
    out.close();
}

fn stroke_open(
    out: &mut Path,
    pts: &[Point],
    half: f32,
    start_cap: LineCap,
    end_cap: LineCap,
    join: LineJoin,
    miter_limit: f32,
) {
    let segs: Vec<(Point, Point, Point, Point)> = pts
        .windows(2)
        .filter_map(|w| {
            let d = unit(sub(w[1], w[0]))?;
            let n = perp(d);
            Some((w[0], w[1], d, n))
        })
        .collect();
    if segs.is_empty() {
        draw_dot_cap(out, pts[0], half, start_cap, end_cap);
        return;
    }

    let first = segs[0];
    let last = *segs.last().unwrap_or(&first);

    // Forward pass along the left side (+normal).
    out.move_to(add(first.0, scale(first.3, half)));
    out.line_to(add(first.1, scale(first.3, half)));
    for pair in segs.windows(2) {
        let (_, p, d0, n0) = pair[0];
        let (_, b, d1, n1) = pair[1];
        append_join(out, p, d0, n0, d1, n1, half, join, miter_limit);
        out.line_to(add(b, scale(n1, half)));
    }

    // End cap transitions from left (+n) to right (-n).
    append_cap(out, last.1, last.2, last.3, half, end_cap);

    // Reverse pass along the right side (-normal).
    out.line_to(sub(last.0, scale(last.3, half)));
    for pair in segs.windows(2).rev() {
        let (a, p, d0, n0) = pair[0];
        let (_, _, d1, n1) = pair[1];
        append_join(
            out,
            p,
            neg(d1),
            neg(n1),
            neg(d0),
            neg(n0),
            half,
            join,
            miter_limit,
        );
        out.line_to(sub(a, scale(n0, half)));
    }

    // Start cap transitions from right (-n) back to left (+n).
    append_cap(out, first.0, neg(first.2), neg(first.3), half, start_cap);
    out.close();
}

fn stroke_closed(out: &mut Path, pts: &[Point], half: f32, join: LineJoin, miter_limit: f32) {
    let mut segs: Vec<(Point, Point, Point, Point)> = Vec::with_capacity(pts.len());
    for i in 0..pts.len() {
        let a = pts[i];
        let b = pts[(i + 1) % pts.len()];
        if let Some(d) = unit(sub(b, a)) {
            segs.push((a, b, d, perp(d)));
        }
    }
    if segs.is_empty() {
        return;
    }

    // Left contour (+normal), forward winding.
    let first = segs[0];
    out.move_to(add(first.0, scale(first.3, half)));
    for i in 0..segs.len() {
        let (_, p, d0, n0) = segs[i];
        let (_, _, d1, n1) = segs[(i + 1) % segs.len()];
        out.line_to(add(p, scale(n0, half)));
        append_join(out, p, d0, n0, d1, n1, half, join, miter_limit);
    }
    out.close();

    // Right contour (-normal), opposite winding so inner hole cancels under non-zero rule.
    let last = segs[segs.len() - 1];
    out.move_to(sub(last.1, scale(last.3, half)));
    for i in (0..segs.len()).rev() {
        let (a, _, d0, n0) = segs[i];
        let prev = segs[(i + segs.len() - 1) % segs.len()];
        out.line_to(sub(a, scale(n0, half)));
        append_join(
            out,
            a,
            neg(d0),
            neg(n0),
            neg(prev.2),
            neg(prev.3),
            half,
            join,
            miter_limit,
        );
    }
    out.close();
}

/// Connects `p + n0 * half` to `p + n1 * half` at vertex `p`.
#[allow(clippy::too_many_arguments)]
fn append_join(
    out: &mut Path,
    p: Point,
    d0: Point,
    n0: Point,
    d1: Point,
    n1: Point,
    half: f32,
    join: LineJoin,
    miter_limit: f32,
) {
    let p_in = add(p, scale(n0, half));
    let p_out = add(p, scale(n1, half));
    let cross = d0.x * d1.y - d0.y * d1.x;
    let dot_n = (n0.x * n1.x + n0.y * n1.y).clamp(-1.0, 1.0);
    // Nearly collinear continuation: no join geometry needed.
    if dot_n > 1.0 - 1e-6 && cross.abs() < 1e-5 {
        out.line_to(p_out);
        return;
    }
    // Inner corner (turn toward +normal side): step through vertex to avoid self-intersection fold.
    if cross > 0.0 {
        out.line_to(p);
        out.line_to(p_out);
        return;
    }
    // Outer corner (turn away from +normal side, cross <= 0).
    match join {
        LineJoin::Bevel => {
            out.line_to(p_out);
        }
        LineJoin::Round => {
            let angle = dot_n.acos();
            append_arc(out, p, n0, n1, half, angle);
        }
        LineJoin::Miter | LineJoin::MiterClip => {
            // Bisector direction of the outer normals n0 and n1.
            let bisector_raw = add(n0, n1);
            let Some(bisector) = unit(bisector_raw) else {
                // 180-degree reversal: miter length is infinite.
                if join == LineJoin::MiterClip {
                    let clip_dist = miter_limit * half;
                    let c0 = add(p_in, scale(d0, clip_dist));
                    let c1 = add(p_out, scale(d0, clip_dist));
                    out.line_to(c0);
                    out.line_to(c1);
                }
                out.line_to(p_out);
                return;
            };
            let cos_half = (n0.x * bisector.x + n0.y * bisector.y).abs();
            let ratio = if cos_half > EPS {
                1.0 / cos_half
            } else {
                f32::INFINITY
            };
            if ratio <= miter_limit {
                let tip = add(p, scale(bisector, half * ratio));
                out.line_to(tip);
                out.line_to(p_out);
            } else if join == LineJoin::MiterClip {
                // Cut the miter symmetrically at distance `miter_limit * half` along `bisector`.
                let tip_dist = miter_limit * half;
                let center = add(p, scale(bisector, tip_dist));
                let perp_b = Point::new(-bisector.y, bisector.x);
                let sin_half = (1.0 - cos_half * cos_half).max(0.0).sqrt();
                let clip_half = if sin_half > EPS {
                    (half - tip_dist * cos_half).max(0.0) / sin_half
                } else {
                    0.0
                };
                // Pick the orientation matching p_in -> p_out.
                let side = if dot(sub(p_out, p_in), perp_b) >= 0.0 {
                    perp_b
                } else {
                    neg(perp_b)
                };
                out.line_to(sub(center, scale(side, clip_half)));
                out.line_to(add(center, scale(side, clip_half)));
                out.line_to(p_out);
            } else {
                // Standard miter past limit falls back to bevel.
                out.line_to(p_out);
            }
        }
    }
}

/// Appends a cap from `p + n * half` around direction `dir` to `p - n * half`.
fn append_cap(out: &mut Path, p: Point, dir: Point, n: Point, half: f32, cap: LineCap) {
    let end = sub(p, scale(n, half));
    match cap {
        LineCap::Butt => {
            out.line_to(end);
        }
        LineCap::Square => {
            out.line_to(add(add(p, scale(n, half)), scale(dir, half)));
            out.line_to(add(end, scale(dir, half)));
            out.line_to(end);
        }
        LineCap::Triangle => {
            out.line_to(add(p, scale(dir, half)));
            out.line_to(end);
        }
        LineCap::Round => {
            // Two 90-degree cubic Bezier arcs from +n through +dir to -n.
            let k = 0.552_284_8 * half;
            let p0 = add(p, scale(n, half));
            let mid = add(p, scale(dir, half));
            out.curve_to(add(p0, scale(dir, k)), add(mid, scale(n, k)), mid);
            out.curve_to(sub(mid, scale(n, k)), add(end, scale(dir, k)), end);
        }
    }
}

/// Appends a circular arc centered at `p` from unit vector `u0` to `u1` across `angle` radians.
fn append_arc(out: &mut Path, p: Point, u0: Point, u1: Point, radius: f32, angle: f32) {
    if angle <= EPS {
        out.line_to(add(p, scale(u1, radius)));
        return;
    }
    let steps = (angle / FRAC_PI_2).ceil().clamp(1.0, 4.0) as usize;
    let step_angle = angle / steps as f32;
    // Direction of sweep from u0 toward u1.
    let sign = if u0.x * u1.y - u0.y * u1.x >= 0.0 {
        1.0_f32
    } else {
        -1.0_f32
    };
    let k = (4.0 / 3.0) * (step_angle * 0.25).tan();
    let mut cur = u0;
    for step in 0..steps {
        let next = if step + 1 == steps {
            u1
        } else {
            rotate_vec(cur, sign * step_angle)
        };
        let t0 = Point::new(-sign * cur.y, sign * cur.x);
        let t1 = Point::new(-sign * next.y, sign * next.x);
        let a = add(p, scale(cur, radius));
        let b = add(p, scale(next, radius));
        out.curve_to(
            add(a, scale(t0, radius * k)),
            sub(b, scale(t1, radius * k)),
            b,
        );
        cur = next;
    }
}

fn rotate_vec(v: Point, angle: f32) -> Point {
    let (s, c) = angle.sin_cos();
    Point::new(v.x * c - v.y * s, v.x * s + v.y * c)
}

fn add(a: Point, b: Point) -> Point {
    Point::new(a.x + b.x, a.y + b.y)
}

fn sub(a: Point, b: Point) -> Point {
    Point::new(a.x - b.x, a.y - b.y)
}

fn scale(v: Point, s: f32) -> Point {
    Point::new(v.x * s, v.y * s)
}

fn neg(v: Point) -> Point {
    Point::new(-v.x, -v.y)
}

fn dot(a: Point, b: Point) -> f32 {
    a.x * b.x + a.y * b.y
}

fn dist(a: Point, b: Point) -> f32 {
    (b.x - a.x).hypot(b.y - a.y)
}

fn unit(v: Point) -> Option<Point> {
    let len = v.x.hypot(v.y);
    (len > EPS).then(|| Point::new(v.x / len, v.y / len))
}

fn perp(d: Point) -> Point {
    Point::new(-d.y, d.x)
}

fn midpoint(a: Point, b: Point) -> Point {
    Point::new((a.x + b.x) * 0.5, (a.y + b.y) * 0.5)
}

fn lerp(a: Point, b: Point, t: f32) -> Point {
    Point::new(a.x + (b.x - a.x) * t, a.y + (b.y - a.y) * t)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_styles_requiring_expansion() {
        assert!(!needs_expansion(&StrokeStyle::default()));
        assert!(needs_expansion(&StrokeStyle {
            start_cap: LineCap::Triangle,
            end_cap: LineCap::Triangle,
            ..StrokeStyle::default()
        }));
        assert!(needs_expansion(&StrokeStyle {
            join: LineJoin::MiterClip,
            ..StrokeStyle::default()
        }));
        assert!(needs_expansion(&StrokeStyle {
            start_cap: LineCap::Round,
            end_cap: LineCap::Square,
            ..StrokeStyle::default()
        }));
    }

    #[test]
    fn triangle_cap_reaches_half_width_beyond_endpoints() {
        let mut path = Path::new();
        path.move_to(Point::new(10.0, 20.0))
            .line_to(Point::new(50.0, 20.0));
        let style = StrokeStyle {
            width: 10.0,
            start_cap: LineCap::Triangle,
            end_cap: LineCap::Triangle,
            ..StrokeStyle::default()
        };
        let outline = expand_stroke(&path, &style);
        let bounds = outline.bounds();
        assert!((bounds.x0 - 5.0).abs() < 1e-3, "{bounds:?}");
        assert!((bounds.x1 - 55.0).abs() < 1e-3, "{bounds:?}");
        assert!((bounds.y0 - 15.0).abs() < 1e-3, "{bounds:?}");
        assert!((bounds.y1 - 25.0).abs() < 1e-3, "{bounds:?}");
    }

    #[test]
    fn miter_clip_caps_sharp_corner_at_limit() {
        let mut path = Path::new();
        path.move_to(Point::new(0.0, 0.0))
            .line_to(Point::new(100.0, 0.0))
            .line_to(Point::new(0.0, 10.0));
        let style = StrokeStyle {
            width: 10.0,
            join: LineJoin::MiterClip,
            miter_limit: 2.0,
            ..StrokeStyle::default()
        };
        let outline = expand_stroke(&path, &style);
        let bounds = outline.bounds();
        // Miter clip limits protrusion to 2 * half = 10 beyond x = 100.
        assert!(bounds.x1 <= 110.5 && bounds.x1 >= 108.0, "{bounds:?}");
    }
}
