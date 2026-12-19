/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! What Hub hands a ScreenCaptureServer of a source that the user chose in the browser's own picker or through the
//! desktop's portal, which is the source's platform payload, and what Hub keeps for the server meanwhile.

use std::fmt;

use super::chosen_source_payload::ChosenSourcePayload;
use super::{KeptForChosenSource, SurfaceKind};

pub struct PreparedChosenSource {
    pub platform_payload: Vec<u8>,
    pub kept: Option<KeptForChosenSource>,
}

#[derive(Debug)]
pub enum ChosenSourceError {
    SourceIsGone,
    PayloadIsTooLarge,
    #[cfg(windows)]
    Windows(windows::core::Error),
}

impl fmt::Display for ChosenSourceError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::SourceIsGone => formatter.write_str("the source is gone"),
            Self::PayloadIsTooLarge => formatter.write_str("the payload is too large to hand over"),
            #[cfg(windows)]
            Self::Windows(error) => write!(formatter, "{error}"),
        }
    }
}

#[cfg(not(windows))]
pub fn prepare_chosen_source(
    _kind: SurfaceKind,
    native_handle: u64,
) -> Result<PreparedChosenSource, ChosenSourceError> {
    let platform_payload = ChosenSourcePayload {
        native_handle,
        capture_item: &[],
    }
    .encode()
    .ok_or(ChosenSourceError::PayloadIsTooLarge)?;
    Ok(PreparedChosenSource {
        platform_payload,
        kept: None,
    })
}

#[cfg(windows)]
pub fn prepare_chosen_source(kind: SurfaceKind, native_handle: u64) -> Result<PreparedChosenSource, ChosenSourceError> {
    use super::capture_items_windows::{CaptureItemError, hand_out_capture_item};

    let (item, marshalled_item) = hand_out_capture_item(kind, native_handle).map_err(|error| match error {
        CaptureItemError::SourceIsGone => ChosenSourceError::SourceIsGone,
        CaptureItemError::Windows(error) => ChosenSourceError::Windows(error),
    })?;
    // NB: An item that is not handed over is cut off from COM as it drops here.
    let platform_payload = ChosenSourcePayload {
        native_handle,
        capture_item: &marshalled_item,
    }
    .encode()
    .ok_or(ChosenSourceError::PayloadIsTooLarge)?;
    Ok(PreparedChosenSource {
        platform_payload,
        kept: Some(Box::new(item)),
    })
}
