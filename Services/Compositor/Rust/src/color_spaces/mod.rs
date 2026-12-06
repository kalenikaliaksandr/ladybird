/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! The descriptions of the color spaces that the renderer converts the pixels of images, video frames and canvases
//! from, see `FfiColorSpace`: of the code points of ITU-T H.273, and of ICC profiles. The C++ side hands over the data
//! of a `Gfx::ColorSpace`.

mod cicp;
mod curves;
mod icc_profile;

use crate::raster_host::{ColorSpaceKind, FfiColorSpace};
use crate::surfaces::gpu_composition::invert3;
use cicp::Transfer;
use curves::{LEVEL, SRGB};
use icc_profile::{CodePoints, DataColorSpace, ToneCurve};
use std::sync::{Mutex, PoisonError};

/// How far one parametric curve may be from the tone curves of a profile for no other curve to be tried: a difference
/// below half a level of 8 bits leaves the pixels as the curves themselves would.
const MAX_CURVE_ERROR: f64 = 0.5 * LEVEL;

/// How far the curve of sRGB may be from the tone curves of a profile to be taken in their place, so that the pixels
/// can be told to be in sRGB.
const MAX_SRGB_CURVE_ERROR: f64 = 0.25 * LEVEL;

/// How far an entry of the map to XYZ D50 of a profile with the curve of sRGB may be from that of sRGB for the profile
/// to be taken as sRGB, which draws the pixels as they are. The profiles of sRGB in use differ from each other and from
/// the map of the renderer by up to 0.00025, by how they adapt to D50 and round.
const MAX_SRGB_MATRIX_DIFFERENCE: f64 = 1.0 / 1024.0;

/// ITU-R BT.2408, section 2.2: the luminance of the reference white of HDR content in cd/m², which maps to 1.
const REFERENCE_WHITE: f64 = 203.0;

/// ITU-R BT.2100, table 5: the nominal peak luminance in cd/m² of the display that the OOTF of HLG is for, and the
/// system gamma for it.
const HLG_PEAK: f64 = 1000.0;
const HLG_SYSTEM_GAMMA: f64 = 1.2;

/// ICC.1, section 6.3.4.2: the white of the profile connection space, D50, which the gray of a gray profile maps to.
const D50: [f64; 3] = [0.9642, 1.0, 0.8249];

/// The description of the color space of code points that `Gfx::ColorSpace::from_cicp()` takes.
#[unsafe(no_mangle)]
pub extern "C" fn compositor_color_space_of_code_points(
    color_primaries: u8,
    transfer_characteristics: u8,
) -> FfiColorSpace {
    let (Some(to_xyz_d50), Some(transfer)) = (
        cicp::primaries_to_xyz_d50(color_primaries),
        cicp::transfer(transfer_characteristics),
    ) else {
        return other();
    };
    if matches!(color_primaries, 1 | 2) && transfer == Transfer::Parametric(SRGB) {
        return FfiColorSpace::default();
    }
    described(&to_xyz_d50, transfer)
}

/// The description of the color space of the bytes of an ICC profile. A profile that cannot be read is drawn as sRGB.
/// The last few descriptions are kept, so that a profile is read once.
#[unsafe(no_mangle)]
pub extern "C" fn compositor_color_space_of_icc_profile(bytes: ak::Span<'_, u8>) -> FfiColorSpace {
    let bytes = bytes.as_slice();
    if let Some(description) = cached_description(bytes) {
        return description;
    }
    let description = describe_icc_profile(bytes);
    keep_description(bytes, description);
    description
}

fn describe_icc_profile(bytes: &[u8]) -> FfiColorSpace {
    let Some(profile) = icc_profile::parse(bytes) else {
        return FfiColorSpace::default();
    };
    // Profiles of other color models, such as CMYK, are drawn as sRGB.
    let (to_xyz_d50, curves) = match profile.data_color_space {
        DataColorSpace::Rgb => (profile.colorants, profile.rgb_curves),
        DataColorSpace::Gray => (
            Some([[D50[0], 0.0, 0.0], [0.0, D50[1], 0.0], [0.0, 0.0, D50[2]]]),
            profile.gray_curve.map(|curve| [curve; 3]),
        ),
        DataColorSpace::Other => return FfiColorSpace::default(),
    };
    // The curves of PQ and HLG have no tone curve tags, so the code points tell them. ICC.1, section 10.3.
    if let Some(code_points) = profile.code_points
        && let Some(description) = described_by_code_points(code_points, to_xyz_d50)
    {
        return description;
    }
    // A profile with lookup tables alone is drawn as sRGB.
    let (Some(to_xyz_d50), Some(curves)) = (to_xyz_d50, curves) else {
        return FfiColorSpace::default();
    };
    if invert3(&to_xyz_d50).is_none() {
        return FfiColorSpace::default();
    }
    let Some(curve) = one_curve(&curves) else {
        return FfiColorSpace::default();
    };
    if curve == SRGB
        && to_xyz_d50
            .iter()
            .flatten()
            .zip(compositor_renderer::srgb_to_xyz_d50().iter().flatten())
            .all(|(value, srgb)| (value - srgb).abs() <= MAX_SRGB_MATRIX_DIFFERENCE)
    {
        return FfiColorSpace::default();
    }
    described(&to_xyz_d50, Transfer::Parametric(curve))
}

/// The description from the code points of a cicp tag where their transfer function is that of PQ or HLG, None for
/// other code points. Unspecified primaries are those of the colorant tags.
fn described_by_code_points(code_points: CodePoints, colorants: Option<[[f64; 3]; 3]>) -> Option<FfiColorSpace> {
    // Only RGB values without a matrix of luma and chroma, in the full range.
    if code_points.matrix_coefficients != 0 || code_points.full_range != 1 {
        return None;
    }
    let transfer = cicp::transfer(code_points.transfer_characteristics)?;
    if !matches!(transfer, Transfer::Pq | Transfer::Hlg) {
        return None;
    }
    let to_xyz_d50 = match code_points.color_primaries {
        2 => colorants.or_else(|| cicp::primaries_to_xyz_d50(2)),
        primaries => cicp::primaries_to_xyz_d50(primaries),
    };
    Some(match to_xyz_d50 {
        Some(to_xyz_d50) if invert3(&to_xyz_d50).is_some() => described(&to_xyz_d50, transfer),
        _ => FfiColorSpace::default(),
    })
}

/// One parametric curve for the tone curves of all three channels, as the renderer takes one: the curve of sRGB where
/// it is close enough, or else that of green, red or blue, fitted where it is a table. The first of them within
/// `MAX_CURVE_ERROR` of all three channels is taken, or else the closest. None where no channel gives a curve.
fn one_curve(curves: &[ToneCurve<'_>; 3]) -> Option<[f64; 7]> {
    let error = |parameters: &[f64; 7]| {
        curves
            .iter()
            .map(|curve| curves::max_error(parameters, curve))
            .fold(0.0, f64::max)
    };
    if error(&SRGB) <= MAX_SRGB_CURVE_ERROR {
        return Some(SRGB);
    }
    // Green carries the most light.
    let [red, green, blue] = curves;
    let mut tried: Vec<&ToneCurve<'_>> = Vec::with_capacity(3);
    let mut closest: Option<([f64; 7], f64)> = None;
    for curve in [green, red, blue] {
        if tried.contains(&curve) {
            continue;
        }
        tried.push(curve);
        let candidate = match curve {
            ToneCurve::Parametric(parameters) => Some(*parameters),
            ToneCurve::Table(_) => curves::fit_table(curve),
        };
        let Some(candidate) = candidate else {
            continue;
        };
        let candidate_error = error(&candidate);
        if candidate_error <= MAX_CURVE_ERROR {
            return Some(candidate);
        }
        if closest.is_none_or(|(_, closest_error)| candidate_error < closest_error) {
            closest = Some((candidate, candidate_error));
        }
    }
    closest.map(|(candidate, _)| candidate)
}

fn described(to_xyz_d50: &[[f64; 3]; 3], transfer: Transfer) -> FfiColorSpace {
    let (kind, values) = match transfer {
        Transfer::Parametric(parameters) => (ColorSpaceKind::Parametric, parameters),
        Transfer::Pq => (ColorSpaceKind::Pq, [0.0, REFERENCE_WHITE, 0.0, 0.0, 0.0, 0.0, 0.0]),
        Transfer::Hlg => (
            ColorSpaceKind::Hlg,
            [0.0, REFERENCE_WHITE, HLG_PEAK, HLG_SYSTEM_GAMMA, 0.0, 0.0, 0.0],
        ),
    };
    FfiColorSpace {
        kind,
        to_xyz_d50: to_xyz_d50.map(|row| row.map(|value| value as f32)),
        transfer: values.map(|value| value as f32),
    }
}

fn other() -> FfiColorSpace {
    FfiColorSpace {
        kind: ColorSpaceKind::Other,
        ..FfiColorSpace::default()
    }
}

/// The descriptions of the profiles read last, with a copy of their bytes. They take at most `MAX_CACHED_BYTES`, and a
/// larger profile is not kept.
struct CachedDescription {
    bytes: Box<[u8]>,
    description: FfiColorSpace,
}

const MAX_CACHED_DESCRIPTIONS: usize = 32;
const MAX_CACHED_BYTES: usize = 16 * 1024 * 1024;

static CACHED_DESCRIPTIONS: Mutex<Vec<CachedDescription>> = Mutex::new(Vec::new());

fn cached_description(bytes: &[u8]) -> Option<FfiColorSpace> {
    let cache = CACHED_DESCRIPTIONS.lock().unwrap_or_else(PoisonError::into_inner);
    cache
        .iter()
        .find(|entry| *entry.bytes == *bytes)
        .map(|entry| entry.description)
}

fn keep_description(bytes: &[u8], description: FfiColorSpace) {
    if bytes.len() > MAX_CACHED_BYTES {
        return;
    }
    let mut cache = CACHED_DESCRIPTIONS.lock().unwrap_or_else(PoisonError::into_inner);
    if cache.iter().any(|entry| *entry.bytes == *bytes) {
        return;
    }
    // The oldest go first.
    while cache.len() >= MAX_CACHED_DESCRIPTIONS
        || cache.iter().map(|entry| entry.bytes.len()).sum::<usize>() + bytes.len() > MAX_CACHED_BYTES
    {
        cache.remove(0);
    }
    cache.push(CachedDescription {
        bytes: bytes.into(),
        description,
    });
}
