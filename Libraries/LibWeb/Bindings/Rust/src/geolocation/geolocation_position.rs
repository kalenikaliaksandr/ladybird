/*
 * Copyright (c) 2025, Jelle Raaijmakers <jelle@ladybird.org>
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! GeolocationPosition, https://w3c.github.io/geolocation/#position_interface

use libjs_rust::api::{Trace, Vm};

use crate::bindings::WebIdlResult;
use crate::bindings::interface::{Ref, Wrappable, allocate};
use crate::bindings::world::BrandedCallContext;
use crate::geolocation::geolocation_coordinates::GeolocationCoordinates;
use crate::snapshot::prelude::*;

// https://w3c.github.io/geolocation/#dom-geolocationposition
#[derive(Trace)]
pub(crate) struct GeolocationPosition {
    coords: Ref<GeolocationCoordinates>,
    #[gc(untraced)]
    timestamp: u64,

    // https://w3c.github.io/geolocation/#dfn-ishighaccuracy
    #[gc(untraced)]
    is_high_accuracy: bool,
}

impl Wrappable for GeolocationPosition {}

impl GeolocationPosition {
    pub(crate) fn create(
        vm: &Vm,
        coords: Ref<GeolocationCoordinates>,
        timestamp: u64,
        is_high_accuracy: bool,
    ) -> Ref<Self> {
        allocate(vm, |_| Self {
            coords,
            timestamp,
            is_high_accuracy,
        })
    }

    pub(crate) fn coords(&self, _: &BrandedCallContext<'_>) -> WebIdlResult<Ref<GeolocationCoordinates>> {
        Ok(self.coords)
    }

    pub(crate) fn timestamp(&self, _: &BrandedCallContext<'_>) -> WebIdlResult<u64> {
        Ok(self.timestamp)
    }

    pub(crate) fn timestamp_value(&self) -> u64 {
        self.timestamp
    }

    pub(crate) fn is_high_accuracy(&self) -> bool {
        self.is_high_accuracy
    }
}

/// https://w3c.github.io/geolocation/#dom-geolocationposition
#[derive(Snapshot)]
pub(crate) struct SavedGeolocationPosition {
    #[snapshot("coords")]
    coords: Ref<GeolocationCoordinates>,
    #[snapshot("timestamp")]
    timestamp: u64,
    #[snapshot("[[isHighAccuracy]]")]
    is_high_accuracy: bool,
}

impl SavedInterface for GeolocationPosition {
    type Saved = SavedGeolocationPosition;

    fn to_saved(&self, _: &mut Writer<'_>) -> Self::Saved {
        let Self {
            coords,
            timestamp,
            is_high_accuracy,
        } = self;
        SavedGeolocationPosition {
            coords: *coords,
            timestamp: *timestamp,
            is_high_accuracy: *is_high_accuracy,
        }
    }

    fn from_saved(saved: Self::Saved, _: &mut Loader<'_>) -> Result<Self, Refusal> {
        Ok(Self {
            coords: saved.coords,
            timestamp: saved.timestamp,
            is_high_accuracy: saved.is_high_accuracy,
        })
    }

    fn after_load(_: Ref<Self>, _: &mut Loader<'_>) -> Result<(), Refusal> {
        // NB: Nothing else knows of a new one.
        Ok(())
    }
}
