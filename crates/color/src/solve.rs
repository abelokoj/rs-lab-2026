//! Finds the inputs of a color space that give a wanted color.

use crate::math::{Xyz, invert as invert_matrix, xyz_to_lab};

/// Refinement rounds; well-behaved spaces settle in about five.
const ROUNDS: usize = 24;
/// Step for measuring slopes.
const STEP: f32 = 1.0 / 256.0;
/// Squared Lab distance that counts as found (0.005 of a Lab unit).
const FOUND: f32 = 2.5e-5;

/// Distance in L*a*b* from `goal`, by axis and squared.
fn measure(goal: [f32; 3], color: Xyz) -> ([f32; 3], f32) {
    let lab = xyz_to_lab(color);
    let miss = [lab[0] - goal[0], lab[1] - goal[1], lab[2] - goal[2]];
    let cost = dot(miss, miss);
    (miss, if cost.is_finite() { cost } else { f32::MAX })
}

/// Fills `out` with values in `0..=1` whose color under `forward` is nearest to `target`.
///
/// Nearest means the smallest distance in L*a*b*. It needs no inverse table, so it
/// serves spaces that only define the forward direction.
pub(crate) fn nearest_inputs(target: Xyz, out: &mut [f32], forward: impl Fn(&[f32]) -> Xyz) {
    let goal = xyz_to_lab(target);
    out.fill(0.0);
    let (_, mut cost) = measure(goal, forward(out));
    let mut trial = vec![0.0_f32; out.len()];
    let singles = if out.len() > 1 { out.len() } else { 0 };
    for start in 0..4 + singles {
        if cost <= FOUND {
            return;
        }
        match start.checked_sub(4) {
            None => trial.fill((start + 1) as f32 / 4.0),
            Some(single) => {
                for (i, value) in trial.iter_mut().enumerate() {
                    *value = if i == single { 1.0 } else { 0.0 };
                }
            }
        }
        let (_, new_cost) = measure(goal, forward(&trial));
        if new_cost < cost {
            out.copy_from_slice(&trial);
            cost = new_cost;
        }
    }
    refine_inputs(target, out, forward);
}

/// Improves the values in `out`, which must be in `0..=1`; see [`nearest_inputs`].
///
/// This is a damped Gauss-Newton search that keeps every value in range and, when many
/// answers are equally good, stays close to where it started.
pub(crate) fn refine_inputs(target: Xyz, out: &mut [f32], forward: impl Fn(&[f32]) -> Xyz) {
    let goal = xyz_to_lab(target);
    let (mut miss, mut cost) = measure(goal, forward(out));
    let mut trial = vec![0.0_f32; out.len()];
    let mut slopes = vec![[0.0_f32; 3]; out.len()];
    let mut damping = 1e-3_f64;
    for _ in 0..ROUNDS {
        if cost <= FOUND {
            return;
        }
        trial.copy_from_slice(out);
        for (i, stored) in slopes.iter_mut().enumerate() {
            let value = out[i];
            let step = if value + STEP <= 1.0 { STEP } else { -STEP };
            trial[i] = value + step;
            let (moved, _) = measure(goal, forward(&trial));
            trial[i] = value;
            let slope: [f32; 3] = std::array::from_fn(|k| (moved[k] - miss[k]) / step);
            let gradient = dot(slope, miss);
            // A value at its limit that wants to go further is left out of this round.
            let stuck = (value <= 0.0 && gradient > 0.0) || (value >= 1.0 && gradient < 0.0);
            let usable = !stuck && slope.iter().all(|s| s.is_finite());
            *stored = if usable { slope } else { [0.0; 3] };
        }
        let mut normal = [0.0_f64; 9];
        for slope in &slopes {
            for (k, cell) in normal.iter_mut().enumerate() {
                *cell += f64::from(slope[k / 3]) * f64::from(slope[k % 3]);
            }
        }
        let size = (normal[0] + normal[4] + normal[8]) / 3.0 + 1e-6;
        let mut improved = false;
        for _ in 0..8 {
            let mut damped = normal;
            for k in [0, 4, 8] {
                damped[k] += damping * size;
            }
            if let Some(inverse) = invert_matrix(&damped) {
                let weights: [f32; 3] = std::array::from_fn(|k| {
                    (0..3)
                        .map(|j| inverse[3 * k + j] * f64::from(miss[j]))
                        .sum::<f64>() as f32
                });
                for ((t, value), slope) in trial.iter_mut().zip(out.iter()).zip(&slopes) {
                    *t = (value - dot(*slope, weights)).clamp(0.0, 1.0);
                }
                let (new_miss, new_cost) = measure(goal, forward(&trial));
                if new_cost < cost * 0.9999 {
                    out.copy_from_slice(&trial);
                    (miss, cost) = (new_miss, new_cost);
                    damping = (damping * 0.1).max(1e-7);
                    improved = true;
                    break;
                }
            }
            damping *= 10.0;
        }
        if !improved {
            return;
        }
    }
}

fn dot(a: [f32; 3], b: [f32; 3]) -> f32 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::MatrixModel;

    #[test]
    fn inverts_a_space_it_knows_nothing_about() {
        let model = MatrixModel::srgb();
        for rgb in [[0.2, 0.7, 0.4], [1.0, 0.0, 0.0], [0.5, 0.5, 0.5]] {
            let mut found = [0.0; 3];
            nearest_inputs(model.to_xyz(rgb), &mut found, |v| {
                model.to_xyz([v[0], v[1], v[2]])
            });
            for (a, b) in found.iter().zip(rgb) {
                assert!((a - b).abs() < 0.01, "{found:?} should be {rgb:?}");
            }
        }
    }

    #[test]
    fn survives_a_broken_forward_function() {
        let mut out = [0.5; 2];
        nearest_inputs([0.5; 3], &mut out, |_| [f32::NAN; 3]);
        assert!(out.iter().all(|v| (0.0..=1.0).contains(v)));
    }
}
