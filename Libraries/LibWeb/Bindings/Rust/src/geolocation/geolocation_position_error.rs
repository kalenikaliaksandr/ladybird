/*
 * Copyright (c) 2025, Jelle Raaijmakers <jelle@ladybird.org>
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! GeolocationPositionError, https://w3c.github.io/geolocation/#dom-geolocationpositionerror

use ak::Utf16String;
use libjs_rust::api::{Trace, Vm};

use crate::bindings::WebIdlResult;
use crate::bindings::interface::{Ref, Wrappable, allocate};
use crate::bindings::world::BrandedCallContext;
use crate::geolocation::geolocation_position_error_code::GeolocationPositionErrorCode;
use crate::snapshot::prelude::*;

// https://w3c.github.io/geolocation/#dom-geolocationpositionerror
#[derive(Trace)]
pub(crate) struct GeolocationPositionError {
    #[gc(untraced)]
    code: GeolocationPositionErrorCode,
}

impl Wrappable for GeolocationPositionError {}

impl GeolocationPositionError {
    pub(crate) fn create(vm: &Vm, code: GeolocationPositionErrorCode) -> Ref<Self> {
        allocate(vm, |_| Self { code })
    }

    pub(crate) fn code(&self, _: &BrandedCallContext<'_>) -> WebIdlResult<u16> {
        Ok(self.code as u16)
    }

    // https://w3c.github.io/geolocation/#message-attribute
    pub(crate) fn message(&self, _: &BrandedCallContext<'_>) -> WebIdlResult<Utf16String> {
        // The message attribute is a developer-friendly textual description of the code attribute.
        let message: &[u8] = match self.code {
            GeolocationPositionErrorCode::PositionUnavailable => b"Position unavailable",
            GeolocationPositionErrorCode::PermissionDenied => b"Permission denied",
            GeolocationPositionErrorCode::Timeout => b"Timeout",
        };
        Ok(Utf16String::from_ascii(message))
    }
}

named_values!(GeolocationPositionErrorCode {
    GeolocationPositionErrorCode::PermissionDenied => "PERMISSION_DENIED",
    GeolocationPositionErrorCode::PositionUnavailable => "POSITION_UNAVAILABLE",
    GeolocationPositionErrorCode::Timeout => "TIMEOUT",
});

/// https://w3c.github.io/geolocation/#dom-geolocationpositionerror
#[derive(Snapshot)]
pub(crate) struct SavedGeolocationPositionError {
    #[snapshot("code")]
    code: GeolocationPositionErrorCode,
}

impl SavedInterface for GeolocationPositionError {
    type Saved = SavedGeolocationPositionError;

    fn to_saved(&self, _: &mut Writer<'_>) -> Self::Saved {
        let Self { code } = self;
        SavedGeolocationPositionError { code: *code }
    }

    fn from_saved(saved: Self::Saved, _: &mut Loader<'_>) -> Result<Self, Refusal> {
        Ok(Self { code: saved.code })
    }

    fn after_load(_: Ref<Self>, _: &mut Loader<'_>) -> Result<(), Refusal> {
        // NB: Nothing else knows of a new one.
        Ok(())
    }
}
