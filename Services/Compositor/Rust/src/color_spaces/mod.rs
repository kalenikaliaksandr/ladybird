/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! The descriptions of the color spaces that the renderer converts the pixels of images, video frames and canvases
//! from, see `FfiColorSpace`: of the code points of ITU-T H.273. The C++ side hands over the data of a
//! `Gfx::ColorSpace`.

mod cicp;
mod curves;

use crate::raster_host::{ColorSpaceKind, FfiColorSpace};
use cicp::Transfer;
use curves::SRGB;

/// ITU-R BT.2408, section 2.2: the luminance of the reference white of HDR content in cd/m², which maps to 1.
const REFERENCE_WHITE: f64 = 203.0;

/// ITU-R BT.2100, table 5: the nominal peak luminance in cd/m² of the display that the OOTF of HLG is for, and the
/// system gamma for it.
const HLG_PEAK: f64 = 1000.0;
const HLG_SYSTEM_GAMMA: f64 = 1.2;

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
