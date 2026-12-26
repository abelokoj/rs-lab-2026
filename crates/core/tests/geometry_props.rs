//! Deterministic property tests for core 2D geometry and vector paths.

use rupdf_core::{IntRect, Matrix, Path, Point, Quad, Rect};

const TRIALS: usize = 1_000;

/// Deterministic 64-bit PRNG with zero external dependencies.
#[derive(Clone, Copy)]
struct SplitMix64 {
    state: u64,
}

impl SplitMix64 {
    const fn new(seed: u64) -> Self {
        Self { state: seed }
    }

    const fn next_u64(&mut self) -> u64 {
        self.state = self.state.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.state;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    fn next_unit(&mut self) -> f32 {
        // 24 bits of mantissa precision in [0, 1).
        let bits = (self.next_u64() >> 40) as u32;
        (bits as f32) / ((1_u32 << 24) as f32)
    }

    fn range_f32(&mut self, lo: f32, hi: f32) -> f32 {
        lo + (hi - lo) * self.next_unit()
    }

    fn range_i32(&mut self, lo: i32, hi: i32) -> i32 {
        let span = u64::from(hi.abs_diff(lo)).saturating_add(1);
        let offset = (self.next_u64() % span) as i64;
        (i64::from(lo) + offset) as i32
    }

    fn point(&mut self, bound: f32) -> Point {
        Point::new(self.range_f32(-bound, bound), self.range_f32(-bound, bound))
    }

    fn rect(&mut self, bound: f32) -> Rect {
        let x0 = self.range_f32(-bound, bound);
        let y0 = self.range_f32(-bound, bound);
        let w = self.range_f32(0.25, bound * 0.5);
        let h = self.range_f32(0.25, bound * 0.5);
        Rect::new(x0, y0, x0 + w, y0 + h)
    }

    fn int_rect(&mut self, bound: i32) -> IntRect {
        let x0 = self.range_i32(-bound, bound);
        let y0 = self.range_i32(-bound, bound);
        let w = self.range_i32(1, bound.max(2));
        let h = self.range_i32(1, bound.max(2));
        IntRect::new(x0, y0, x0 + w, y0 + h)
    }

    fn matrix(&mut self) -> Matrix {
        Matrix::new(
            self.range_f32(-4.0, 4.0),
            self.range_f32(-4.0, 4.0),
            self.range_f32(-4.0, 4.0),
            self.range_f32(-4.0, 4.0),
            self.range_f32(-40.0, 40.0),
            self.range_f32(-40.0, 40.0),
        )
    }

    fn invertible_matrix(&mut self) -> Matrix {
        loop {
            let m = self.matrix();
            if m.determinant().abs() > 0.05 {
                return m;
            }
        }
    }
}

fn matrix_max_diff(lhs: Matrix, rhs: Matrix) -> f32 {
    [
        (lhs.a - rhs.a).abs(),
        (lhs.b - rhs.b).abs(),
        (lhs.c - rhs.c).abs(),
        (lhs.d - rhs.d).abs(),
        (lhs.e - rhs.e).abs(),
        (lhs.f - rhs.f).abs(),
    ]
    .into_iter()
    .fold(0.0_f32, f32::max)
}

fn matrix_norm(m: Matrix) -> f32 {
    [m.a, m.b, m.c, m.d, m.e, m.f]
        .into_iter()
        .map(f32::abs)
        .fold(1.0_f32, f32::max)
}

fn point_dist(lhs: Point, rhs: Point) -> f32 {
    (lhs.x - rhs.x).abs().max((lhs.y - rhs.y).abs())
}

fn rect_contains_with_eps(outer: Rect, inner: Rect, eps: f32) -> bool {
    inner.is_valid()
        && outer.is_valid()
        && inner.x0 >= outer.x0 - eps
        && inner.y0 >= outer.y0 - eps
        && inner.x1 <= outer.x1 + eps
        && inner.y1 <= outer.y1 + eps
}

fn point_in_rect_with_eps(rect: Rect, point: Point, eps: f32) -> bool {
    rect.is_valid()
        && point.x >= rect.x0 - eps
        && point.x <= rect.x1 + eps
        && point.y >= rect.y0 - eps
        && point.y <= rect.y1 + eps
}

fn eval_cubic(p0: Point, p1: Point, p2: Point, p3: Point, t: f32) -> Point {
    let s = 1.0 - t;
    let s2 = s * s;
    let t2 = t * t;
    let x = s2 * s * p0.x + 3.0 * s2 * t * p1.x + 3.0 * s * t2 * p2.x + t2 * t * p3.x;
    let y = s2 * s * p0.y + 3.0 * s2 * t * p1.y + 3.0 * s * t2 * p2.y + t2 * t * p3.y;
    Point::new(x, y)
}

#[test]
fn matrix_associativity_and_identity() {
    let mut rng = SplitMix64::new(0xA1B2_C3D4_E5F6_0001);
    for trial in 0..TRIALS {
        let a = rng.matrix();
        let b = rng.matrix();
        let c = rng.matrix();

        assert_eq!(
            a.concat(Matrix::IDENTITY),
            a,
            "right identity trial {trial}"
        );
        assert_eq!(Matrix::IDENTITY.concat(a), a, "left identity trial {trial}");

        let lhs = a.concat(b).concat(c);
        let rhs = a.concat(b.concat(c));
        let scale = matrix_norm(lhs).max(matrix_norm(rhs));
        let tol = 1e-4 * scale;
        let diff = matrix_max_diff(lhs, rhs);
        assert!(
            diff <= tol,
            "trial {trial}: associativity diff {diff} > tol {tol} (lhs={lhs:?}, rhs={rhs:?})"
        );
    }
}

#[test]
fn matrix_inversion_round_trip() {
    let mut rng = SplitMix64::new(0xA1B2_C3D4_E5F6_0002);

    // Explicit near-threshold determinant check (|det| > 1e-3).
    for scale in [0.035_f32, -0.05, 0.1, 1.0, 25.0] {
        let m = Matrix::scale(scale, scale)
            .concat(Matrix::rotate(37.0))
            .concat(Matrix::translate(12.5, -7.25));
        assert!(m.determinant().abs() > 1e-3);
        let inv = m.invert().expect("well-conditioned matrix must invert");
        let prod = m.concat(inv);
        assert!(
            matrix_max_diff(prod, Matrix::IDENTITY) < 1e-3,
            "scale {scale}: prod={prod:?}"
        );
    }

    for trial in 0..TRIALS {
        let m = rng.invertible_matrix();
        assert!(m.determinant().abs() > 1e-3);
        let inv = m.invert().expect("invertible matrix must invert");

        let right = m.concat(inv);
        let left = inv.concat(m);
        let cond_tol = (1e-3 * matrix_norm(m) * matrix_norm(inv)).max(1e-3);
        assert!(
            matrix_max_diff(right, Matrix::IDENTITY) <= cond_tol,
            "trial {trial}: m*inv={right:?}, tol={cond_tol}"
        );
        assert!(
            matrix_max_diff(left, Matrix::IDENTITY) <= cond_tol,
            "trial {trial}: inv*m={left:?}, tol={cond_tol}"
        );

        let det_prod = m.determinant() * inv.determinant();
        assert!(
            (det_prod - 1.0).abs() < 1e-3,
            "trial {trial}: det(m)*det(inv) = {det_prod}"
        );

        let p = rng.point(50.0);
        let round_trip = inv.transform_point(m.transform_point(p));
        let pt_tol = 1e-3 * matrix_norm(m) * matrix_norm(inv);
        assert!(
            point_dist(round_trip, p) <= pt_tol,
            "trial {trial}: point round-trip {round_trip:?} != {p:?} (tol={pt_tol})"
        );
    }
}

#[test]
fn point_rect_and_quad_transform_laws() {
    let mut rng = SplitMix64::new(0xA1B2_C3D4_E5F6_0003);
    for trial in 0..TRIALS {
        let m1 = rng.matrix();
        let m2 = rng.matrix();
        let m12 = m1.concat(m2);
        let p = rng.point(50.0);

        // Homomorphism on points: (p * m1) * m2 == p * (m1 * m2).
        let seq = m2.transform_point(m1.transform_point(p));
        let combined = m12.transform_point(p);
        let scale = matrix_norm(m12).max(1.0) * 50.0;
        assert!(
            point_dist(seq, combined) <= 1e-3 * scale,
            "trial {trial}: point transform mismatch {seq:?} vs {combined:?}"
        );

        // Vector transform ignores translation and matches difference of transformed points.
        let p2 = rng.point(50.0);
        let delta = Point::new(p2.x - p.x, p2.y - p.y);
        let tv = m1.transform_vector(delta);
        let tp1 = m1.transform_point(p);
        let tp2 = m1.transform_point(p2);
        let diff_tp = Point::new(tp2.x - tp1.x, tp2.y - tp1.y);
        assert!(
            point_dist(tv, diff_tp) <= 1e-3 * matrix_norm(m1) * 100.0,
            "trial {trial}: vector transform mismatch {tv:?} vs {diff_tp:?}"
        );

        // Quad transform equals transformed corners and its bounds equal transform_rect.
        let rect = rng.rect(50.0);
        let quad = Quad::from_rect(rect);
        let t_quad = m1.transform_quad(quad);
        let t_rect = m1.transform_rect(rect);
        let q_bounds = t_quad.bounds();
        let eps = 1e-3 * matrix_norm(m1) * 100.0;
        assert!(
            rect_contains_with_eps(t_rect, q_bounds, eps)
                && rect_contains_with_eps(q_bounds, t_rect, eps),
            "trial {trial}: t_rect={t_rect:?} vs t_quad.bounds={q_bounds:?}"
        );

        // Every interior sample of rect maps inside transform_rect(rect) and inside t_quad.
        for step in 0..=4_u8 {
            let frac = f32::from(step) / 4.0;
            let sample = Point::new(
                rect.x0 + rect.width() * frac,
                rect.y0 + rect.height() * (1.0 - frac),
            );
            let mapped = m1.transform_point(sample);
            assert!(
                point_in_rect_with_eps(t_rect, mapped, eps),
                "trial {trial}: mapped point {mapped:?} outside {t_rect:?}"
            );
        }

        // Sub-multiplicativity of rect transforms: (m1 * m2)(r) <= m2(m1(r)).
        let direct = m12.transform_rect(rect);
        let nested = m2.transform_rect(m1.transform_rect(rect));
        assert!(
            rect_contains_with_eps(nested, direct, 1e-2 * scale),
            "trial {trial}: direct {direct:?} not inside nested {nested:?}"
        );
    }
}

#[test]
fn rect_union_and_intersection_lattice_invariants() {
    let mut rng = SplitMix64::new(0xA1B2_C3D4_E5F6_0004);
    for trial in 0..TRIALS {
        let a = rng.rect(100.0);
        let b = rng.rect(100.0);
        let c = rng.rect(100.0);

        // Commutativity.
        assert_eq!(a.union(b), b.union(a), "union commutativity trial {trial}");
        assert_eq!(
            a.intersect(b),
            b.intersect(a),
            "intersect commutativity trial {trial}"
        );

        // Associativity.
        assert_eq!(
            a.union(b).union(c),
            a.union(b.union(c)),
            "union associativity trial {trial}"
        );
        assert_eq!(
            a.intersect(b).intersect(c),
            a.intersect(b.intersect(c)),
            "intersect associativity trial {trial}"
        );

        // Idempotence.
        assert_eq!(a.union(a), a, "union idempotence trial {trial}");
        assert_eq!(a.intersect(a), a, "intersect idempotence trial {trial}");

        // Absorption.
        assert_eq!(a.union(a.intersect(b)), a, "union absorption trial {trial}");
        assert_eq!(
            a.intersect(a.union(b)),
            a,
            "intersect absorption trial {trial}"
        );

        // Containment ordering.
        let u = a.union(b);
        assert!(u.contains_rect(a), "union contains a trial {trial}");
        assert!(u.contains_rect(b), "union contains b trial {trial}");
        let inter = a.intersect(b);
        if !inter.is_empty() {
            assert!(a.contains_rect(inter), "a contains inter trial {trial}");
            assert!(b.contains_rect(inter), "b contains inter trial {trial}");
        }

        // Empty and invalid identity laws.
        assert_eq!(a.union(Rect::default()), a);
        assert_eq!(Rect::default().union(a), a);
        assert_eq!(a.enclose(Rect::INVALID), a);
        assert_eq!(Rect::INVALID.enclose(a), a);
    }
}

#[test]
fn int_rect_rounding_containment_and_lattice() {
    let mut rng = SplitMix64::new(0xA1B2_C3D4_E5F6_0005);
    for trial in 0..TRIALS {
        let r = rng.rect(500.0);
        let rounded = r.round_out();
        let as_float = Rect::from(rounded);

        // Exact outward containment.
        assert!(
            as_float.contains_rect(r),
            "trial {trial}: round_out {rounded:?} does not contain {r:?}"
        );
        // Tightness: each edge moved outward by strictly less than 1 unit.
        assert!(
            as_float.x0 > r.x0 - 1.0 && as_float.y0 > r.y0 - 1.0,
            "trial {trial}: lower bound too loose ({rounded:?} vs {r:?})"
        );
        assert!(
            as_float.x1 < r.x1 + 1.0 && as_float.y1 < r.y1 + 1.0,
            "trial {trial}: upper bound too loose ({rounded:?} vs {r:?})"
        );

        // Integer lattice laws.
        let ia = rng.int_rect(250);
        let ib = rng.int_rect(250);
        assert_eq!(ia.union(ib), ib.union(ia));
        assert_eq!(ia.intersect(ib), ib.intersect(ia));
        assert!(ia.union(ib).contains_rect(ia));
        assert!(ia.union(ib).contains_rect(ib));
        let iinter = ia.intersect(ib);
        assert!(ia.contains_rect(iinter));
        assert!(ib.contains_rect(iinter));
    }
}

#[test]
fn path_bounds_containment_under_affine_transforms() {
    let mut rng = SplitMix64::new(0xA1B2_C3D4_E5F6_0006);
    for trial in 0..TRIALS {
        let mut path = Path::new();
        let mut samples = Vec::new();
        let start = rng.point(50.0);
        path.move_to(start);
        let mut current = start;
        samples.push(start);

        let segment_count = 2 + (rng.next_u64() % 6) as usize;
        for _ in 0..segment_count {
            match rng.next_u64() % 3 {
                0 => {
                    let next = rng.point(50.0);
                    path.line_to(next);
                    for step in 1..=4_u8 {
                        let t = f32::from(step) / 4.0;
                        samples.push(Point::new(
                            current.x + (next.x - current.x) * t,
                            current.y + (next.y - current.y) * t,
                        ));
                    }
                    current = next;
                }
                1 => {
                    let c1 = rng.point(50.0);
                    let c2 = rng.point(50.0);
                    let end = rng.point(50.0);
                    path.curve_to(c1, c2, end);
                    for step in 0..=8_u8 {
                        let t = f32::from(step) / 8.0;
                        samples.push(eval_cubic(current, c1, c2, end, t));
                    }
                    current = end;
                }
                _ => {
                    let ctrl = rng.point(50.0);
                    let end = rng.point(50.0);
                    path.quad_to(ctrl, end);
                    let c1 = Point::new(
                        current.x + (ctrl.x - current.x) * (2.0 / 3.0),
                        current.y + (ctrl.y - current.y) * (2.0 / 3.0),
                    );
                    let c2 = Point::new(
                        end.x + (ctrl.x - end.x) * (2.0 / 3.0),
                        end.y + (ctrl.y - end.y) * (2.0 / 3.0),
                    );
                    for step in 0..=8_u8 {
                        let t = f32::from(step) / 8.0;
                        samples.push(eval_cubic(current, c1, c2, end, t));
                    }
                    current = end;
                }
            }
        }
        path.close();

        let bounds = path.bounds();
        let ctrl_bounds = path.control_bounds();
        assert!(
            rect_contains_with_eps(ctrl_bounds, bounds, 1e-3),
            "trial {trial}: control_bounds {ctrl_bounds:?} must contain bounds {bounds:?}"
        );
        for &pt in &samples {
            assert!(
                point_in_rect_with_eps(bounds, pt, 1e-3),
                "trial {trial}: sample {pt:?} outside path.bounds() {bounds:?}"
            );
        }

        // Affine transform containment.
        let m = rng.matrix();
        let transformed = path.transformed(m);
        let t_bounds = transformed.bounds();
        let mapped_bounds = m.transform_rect(bounds);
        let eps = 2e-2 * matrix_norm(m) * 50.0;

        assert!(
            rect_contains_with_eps(mapped_bounds, t_bounds, eps),
            "trial {trial}: transformed.bounds() {t_bounds:?} escaped m.transform_rect(bounds) {mapped_bounds:?}"
        );
        assert!(
            rect_contains_with_eps(transformed.control_bounds(), t_bounds, eps),
            "trial {trial}: transformed control_bounds did not contain transformed bounds"
        );
        for &pt in &samples {
            let mapped = m.transform_point(pt);
            assert!(
                point_in_rect_with_eps(t_bounds, mapped, eps),
                "trial {trial}: transformed sample {mapped:?} outside transformed.bounds() {t_bounds:?}"
            );
        }
    }
}
