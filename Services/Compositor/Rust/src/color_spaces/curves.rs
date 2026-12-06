/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! Tone curves as the parametric curve of ICC.1, section 10.18, which is what the renderer evaluates, and a fit of
//! that curve to the samples of a table.
//!
//! The error of a curve is measured where it shows: in light encoded with the curve of sRGB, as a target in sRGB
//! holds it, and in levels of 8 bits.

use super::icc_profile::{ToneCurve, parametric_value};
use ak::math::{log, pow};

/// The curve of sRGB, IEC 61966-2-1, section 5.2.
pub const SRGB: [f64; 7] = [2.4, 1.0 / 1.055, 0.055 / 1.055, 1.0 / 12.92, 0.04045, 0.0, 0.0];

/// One level of 8 bits.
pub const LEVEL: f64 = 1.0 / 255.0;

/// A power law: linear = x^exponent.
pub const fn gamma(exponent: f64) -> [f64; 7] {
    [exponent, 1.0, 0.0, 0.0, 0.0, 0.0, 0.0]
}

/// The most samples of a table that an error is measured at, besides the 256 values of 8 bits.
const MAX_CHECKED_SAMPLES: usize = 4096;

/// Linear light encoded with the curve of sRGB. A negative value is encoded as its magnitude, with the sign kept.
pub fn encoded(linear: f64) -> f64 {
    let magnitude = linear.abs();
    let value = if magnitude <= 0.003_130_8 {
        12.92 * magnitude
    } else {
        1.055 * pow(magnitude, 1.0 / 2.4) - 0.055
    };
    value.copysign(linear)
}

/// The difference of two values of linear light, encoded. A value that is not a number makes it infinite.
fn encoded_difference(left: f64, right: f64) -> f64 {
    let difference = (encoded(left) - encoded(right)).abs();
    if difference.is_nan() { f64::INFINITY } else { difference }
}

/// The largest encoded difference between the parametric curve and the tone curve, at the 256 values of 8 bits and
/// at the samples of a table.
pub fn max_error(parameters: &[f64; 7], curve: &ToneCurve<'_>) -> f64 {
    let mut worst: f64 = 0.0;
    let mut check = |x: f64| worst = worst.max(encoded_difference(parametric_value(parameters, x), curve.value_at(x)));
    for level in 0..=255u8 {
        check(f64::from(level) * LEVEL);
    }
    if let ToneCurve::Table(bytes) = curve {
        let count = bytes.len() / 2;
        let step = count.div_ceil(MAX_CHECKED_SAMPLES).max(1);
        for index in (0..count).step_by(step) {
            check(index as f64 / (count - 1).max(1) as f64);
        }
    }
    worst
}

/// The parameters of the parametric curve closest to the samples of the table that the search finds: a power law with
/// an offset, and a straight part below a breakpoint that meets it there, as the curves of sRGB and of ITU-R BT.709
/// have. None for a table whose last sample is not above its first, or for which the search finds no curve.
///
/// The fit minimizes the squares of the encoded differences at the values of 8 bits (Levenberg-Marquardt), for
/// breakpoints from a coarse list and then around the best one. The caller checks the error of the result.
pub fn fit_table(curve: &ToneCurve<'_>) -> Option<[f64; 7]> {
    let first = curve.value_at(0.0);
    let last = curve.value_at(1.0);
    if last <= first {
        return None;
    }
    // The search runs on every fourth value of 8 bits and on the first 16, where a straight part is. The last fit
    // runs on all 256.
    let all_points = |x: f64| (x, encoded(curve.value_at(x)));
    let coarse_points: Vec<(f64, f64)> = (0..=255u8)
        .filter(|level| *level < 16 || level % 4 == 0 || *level == 255)
        .map(|level| all_points(f64::from(level) * LEVEL))
        .collect();
    let points: Vec<(f64, f64)> = (0..=255u8).map(|level| all_points(f64::from(level) * LEVEL)).collect();
    let fit = Fit { first, last };

    // A first guess at the exponent, from the middle of the table, where no straight part reaches.
    let (mut sum, mut count) = (0.0, 0.0);
    for (x, _) in points.iter().filter(|(x, _)| (0.2..=0.8).contains(x)) {
        let ratio = (curve.value_at(*x) - first) / (last - first);
        if ratio > 0.0 {
            sum += log(ratio) / log(*x);
            count += 1.0;
        }
    }
    let exponent = if count > 0.0 {
        (sum / count).clamp(0.1, 10.0)
    } else {
        1.0
    };
    let guess = [exponent, 0.0, first];

    // Without a straight part first: a power law fits most tables.
    let mut best = fit.solve(&coarse_points, 0.0, guess)?;
    if best.error > 0.05 * LEVEL {
        const BREAKPOINTS: [f64; 11] = [0.01, 0.02, 0.03, 0.045, 0.06, 0.08, 0.1, 0.125, 0.15, 0.2, 0.25];
        let mut coarse_best = (best.clone(), 0.0);
        for breakpoint in BREAKPOINTS {
            let start = fit.start_for(breakpoint, &coarse_best.0, guess);
            if let Some(result) = fit.solve(&coarse_points, breakpoint, start)
                && result.error < coarse_best.0.error
            {
                coarse_best = (result, breakpoint);
            }
        }
        // Then around the best breakpoint, twice, each time in steps of an eighth of the range before.
        let (mut low, mut high) = neighbours(&BREAKPOINTS, coarse_best.1);
        best = coarse_best.0;
        let mut best_breakpoint = coarse_best.1;
        for _ in 0..2 {
            let step = (high - low) / 8.0;
            for index in 0..=8 {
                let breakpoint = low + step * f64::from(index);
                let start = fit.start_for(breakpoint, &best, guess);
                if let Some(result) = fit.solve(&coarse_points, breakpoint, start)
                    && result.error < best.error
                {
                    best = result;
                    best_breakpoint = breakpoint;
                }
            }
            (low, high) = ((best_breakpoint - step).max(0.0), best_breakpoint + step);
        }
    }
    let polished = fit.solve(&points, best.breakpoint, best.unknowns);
    Some(match polished {
        Some(polished) if max_error(&polished.parameters, curve) <= max_error(&best.parameters, curve) => {
            polished.parameters
        }
        _ => best.parameters,
    })
}

/// The entries of the list before and after the value, or 0 for none before.
fn neighbours(list: &[f64], value: f64) -> (f64, f64) {
    let below = list.iter().copied().filter(|entry| *entry < value).fold(0.0, f64::max);
    let above = list.iter().copied().find(|entry| *entry > value).unwrap_or(value);
    (below, above)
}

/// The ends of the table, which the fitted curve keeps: the straight part starts at the first sample, and the power law
/// ends at the last.
struct Fit {
    first: f64,
    last: f64,
}

#[derive(Clone)]
struct Solution {
    /// The exponent g, the offset of the power law along x (beta), and the offset e along y.
    unknowns: [f64; 3],
    breakpoint: f64,
    parameters: [f64; 7],
    /// The largest encoded difference at the points of the fit.
    error: f64,
}

impl Fit {
    /// The curve of the unknowns with the breakpoint d: e + s * ((x + beta) / (1 + beta))^g from d up, with
    /// s = last - e, which is (a * x + b)^g + e with a = s^(1 / g) / (1 + beta) and b = a * beta; and below d, the
    /// straight line from the first sample to the power law at d. None for unknowns that give no such curve, or a
    /// curve that falls.
    fn curve(&self, [g, beta, e]: [f64; 3], d: f64) -> Option<[f64; 7]> {
        let scale = self.last - e;
        if !(g > 0.05 && g < 64.0 && 1.0 + beta > 1e-6 && beta >= -d && scale > 0.0) {
            return None;
        }
        let a = pow(scale, 1.0 / g) / (1.0 + beta);
        let b = a * beta;
        let (c, f) = if d > 0.0 {
            let at_breakpoint = pow(a * d + b, g) + e;
            ((at_breakpoint - self.first) / d, self.first)
        } else {
            (0.0, 0.0)
        };
        let parameters = [g, a, b, c, d, e, f];
        (c >= 0.0 && parameters.iter().all(|value| value.is_finite())).then_some(parameters)
    }

    /// The encoded differences at the points, or None for unknowns that give no curve.
    fn residuals(&self, points: &[(f64, f64)], unknowns: [f64; 3], d: f64, into: &mut Vec<f64>) -> Option<f64> {
        let parameters = self.curve(unknowns, d)?;
        into.clear();
        let mut sum = 0.0;
        for (x, target) in points {
            let residual = encoded(parametric_value(&parameters, *x)) - target;
            if !residual.is_finite() {
                return None;
            }
            sum += residual * residual;
            into.push(residual);
        }
        Some(sum)
    }

    /// Where a fit with the breakpoint starts: from the best solution so far where it gives a curve with this
    /// breakpoint, or else from the guess.
    fn start_for(&self, d: f64, best: &Solution, guess: [f64; 3]) -> [f64; 3] {
        if self.curve(best.unknowns, d).is_some() {
            best.unknowns
        } else {
            guess
        }
    }

    /// Levenberg-Marquardt from the start, for at most 40 steps.
    fn solve(&self, points: &[(f64, f64)], d: f64, start: [f64; 3]) -> Option<Solution> {
        let mut unknowns = start;
        let mut residuals = Vec::with_capacity(points.len());
        let mut cost = self.residuals(points, unknowns, d, &mut residuals)?;
        let mut trial = Vec::with_capacity(points.len());
        let mut columns: [Vec<f64>; 3] = std::array::from_fn(|_| Vec::with_capacity(points.len()));
        let mut damping = 1e-3;
        for _ in 0..40 {
            // The derivatives, by differences forward, or backward where forward leaves the curves.
            for (index, column) in columns.iter_mut().enumerate() {
                let step = 1e-7 * unknowns[index].abs().max(1.0);
                let mut moved = unknowns;
                moved[index] += step;
                let mut signed_step = step;
                if self.residuals(points, moved, d, &mut trial).is_none() {
                    moved[index] = unknowns[index] - step;
                    signed_step = -step;
                    self.residuals(points, moved, d, &mut trial)?;
                }
                column.clear();
                column.extend(
                    trial
                        .iter()
                        .zip(&residuals)
                        .map(|(moved, residual)| (moved - residual) / signed_step),
                );
            }
            let normal: [[f64; 3]; 3] = std::array::from_fn(|row| {
                std::array::from_fn(|column| columns[row].iter().zip(&columns[column]).map(|(p, q)| p * q).sum())
            });
            let gradient: [f64; 3] =
                std::array::from_fn(|row| columns[row].iter().zip(&residuals).map(|(p, r)| p * r).sum());
            let mut improved = false;
            let mut last_step = [0.0; 3];
            for _ in 0..8 {
                let damped: [[f64; 3]; 3] = std::array::from_fn(|row| {
                    std::array::from_fn(|column| {
                        if row == column {
                            normal[row][column] * (1.0 + damping) + 1e-15
                        } else {
                            normal[row][column]
                        }
                    })
                });
                let Some(step) = solve3(&damped, &gradient.map(|value| -value)) else {
                    damping *= 10.0;
                    continue;
                };
                let moved = std::array::from_fn(|index| unknowns[index] + step[index]);
                if let Some(moved_cost) = self.residuals(points, moved, d, &mut trial)
                    && moved_cost < cost
                {
                    unknowns = moved;
                    cost = moved_cost;
                    std::mem::swap(&mut residuals, &mut trial);
                    damping = (damping / 10.0).max(1e-12);
                    improved = true;
                    last_step = step;
                    break;
                }
                damping *= 10.0;
            }
            if !improved || last_step.iter().all(|value| value.abs() < 1e-12) {
                break;
            }
        }
        let parameters = self.curve(unknowns, d)?;
        let error = residuals
            .iter()
            .fold(0.0, |worst: f64, residual| worst.max(residual.abs()));
        Some(Solution {
            unknowns,
            breakpoint: d,
            parameters,
            error,
        })
    }
}

/// The solution of m * x = v by Cramer's rule, or None where m cannot be inverted.
fn solve3(m: &[[f64; 3]; 3], v: &[f64; 3]) -> Option<[f64; 3]> {
    let determinant = |m: &[[f64; 3]; 3]| {
        m[0][0] * (m[1][1] * m[2][2] - m[1][2] * m[2][1]) - m[0][1] * (m[1][0] * m[2][2] - m[1][2] * m[2][0])
            + m[0][2] * (m[1][0] * m[2][1] - m[1][1] * m[2][0])
    };
    let whole = determinant(m);
    if whole.abs() < 1e-300 || !whole.is_finite() {
        return None;
    }
    let solution: [f64; 3] = std::array::from_fn(|column| {
        let mut replaced = *m;
        for (row, value) in v.iter().enumerate() {
            replaced[row][column] = *value;
        }
        determinant(&replaced) / whole
    });
    solution.iter().all(|value| value.is_finite()).then_some(solution)
}
