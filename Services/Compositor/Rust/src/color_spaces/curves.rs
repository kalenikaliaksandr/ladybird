/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! Tone curves as the parametric curve of ICC.1, section 10.18, which is what the renderer evaluates.

/// The curve of sRGB, IEC 61966-2-1, section 5.2.
pub const SRGB: [f64; 7] = [2.4, 1.0 / 1.055, 0.055 / 1.055, 1.0 / 12.92, 0.04045, 0.0, 0.0];

/// A power law: linear = x^exponent.
pub const fn gamma(exponent: f64) -> [f64; 7] {
    [exponent, 1.0, 0.0, 0.0, 0.0, 0.0, 0.0]
}
