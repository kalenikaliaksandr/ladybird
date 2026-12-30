/*
 * Copyright (c) 2025, Jelle Raaijmakers <jelle@ladybird.org>
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! GeolocationCoordinates, https://w3c.github.io/geolocation/#coordinates_interface

use libjs_rust::api::{Trace, Vm};

use crate::bindings::WebIdlResult;
use crate::bindings::interface::{Ref, Wrappable, allocate};
use crate::bindings::world::BrandedCallContext;
use crate::snapshot::prelude::*;

/// Laid out as Geolocation::CoordinatesData.
#[repr(C)]
pub(crate) struct CoordinatesData {
    accuracy: f64,
    latitude: f64,
    longitude: f64,
    has_altitude: bool,
    altitude: f64,
    has_altitude_accuracy: bool,
    altitude_accuracy: f64,
    has_heading: bool,
    heading: f64,
    has_speed: bool,
    speed: f64,
}

// https://w3c.github.io/geolocation/#coordinates_interface
#[derive(Trace)]
pub(crate) struct GeolocationCoordinates {
    #[gc(untraced)]
    pub(crate) accuracy: f64,
    #[gc(untraced)]
    pub(crate) latitude: f64,
    #[gc(untraced)]
    pub(crate) longitude: f64,
    #[gc(untraced)]
    pub(crate) altitude: Option<f64>,
    #[gc(untraced)]
    pub(crate) altitude_accuracy: Option<f64>,
    #[gc(untraced)]
    pub(crate) heading: Option<f64>,
    #[gc(untraced)]
    pub(crate) speed: Option<f64>,
}

impl Wrappable for GeolocationCoordinates {}

impl GeolocationCoordinates {
    pub(crate) fn create(vm: &Vm, data: &CoordinatesData) -> Ref<Self> {
        let optional = |has_value: bool, value: f64| has_value.then_some(value);
        allocate(vm, |_| Self {
            accuracy: data.accuracy,
            latitude: data.latitude,
            longitude: data.longitude,
            altitude: optional(data.has_altitude, data.altitude),
            altitude_accuracy: optional(data.has_altitude_accuracy, data.altitude_accuracy),
            heading: optional(data.has_heading, data.heading),
            speed: optional(data.has_speed, data.speed),
        })
    }

    pub(crate) fn accuracy(&self, _: &BrandedCallContext<'_>) -> WebIdlResult<f64> {
        Ok(self.accuracy)
    }

    pub(crate) fn latitude(&self, _: &BrandedCallContext<'_>) -> WebIdlResult<f64> {
        Ok(self.latitude)
    }

    pub(crate) fn longitude(&self, _: &BrandedCallContext<'_>) -> WebIdlResult<f64> {
        Ok(self.longitude)
    }

    pub(crate) fn altitude(&self, _: &BrandedCallContext<'_>) -> WebIdlResult<Option<f64>> {
        Ok(self.altitude)
    }

    pub(crate) fn altitude_accuracy(&self, _: &BrandedCallContext<'_>) -> WebIdlResult<Option<f64>> {
        Ok(self.altitude_accuracy)
    }

    pub(crate) fn heading(&self, _: &BrandedCallContext<'_>) -> WebIdlResult<Option<f64>> {
        Ok(self.heading)
    }

    pub(crate) fn speed(&self, _: &BrandedCallContext<'_>) -> WebIdlResult<Option<f64>> {
        Ok(self.speed)
    }
}

/// https://w3c.github.io/geolocation/#coordinates_interface
#[derive(Snapshot)]
pub(crate) struct SavedGeolocationCoordinates {
    #[snapshot("accuracy")]
    accuracy: f64,
    #[snapshot("latitude")]
    latitude: f64,
    #[snapshot("longitude")]
    longitude: f64,
    #[snapshot("altitude")]
    altitude: Option<f64>,
    #[snapshot("altitudeAccuracy")]
    altitude_accuracy: Option<f64>,
    #[snapshot("heading")]
    heading: Option<f64>,
    #[snapshot("speed")]
    speed: Option<f64>,
}

impl SavedInterface for GeolocationCoordinates {
    type Saved = SavedGeolocationCoordinates;

    fn to_saved(&self, _: &mut Writer<'_>) -> Self::Saved {
        let Self {
            accuracy,
            latitude,
            longitude,
            altitude,
            altitude_accuracy,
            heading,
            speed,
        } = *self;
        SavedGeolocationCoordinates {
            accuracy,
            latitude,
            longitude,
            altitude,
            altitude_accuracy,
            heading,
            speed,
        }
    }

    fn from_saved(saved: Self::Saved, _: &mut Loader<'_>) -> Result<Self, Refusal> {
        let SavedGeolocationCoordinates {
            accuracy,
            latitude,
            longitude,
            altitude,
            altitude_accuracy,
            heading,
            speed,
        } = saved;
        Ok(Self {
            accuracy,
            latitude,
            longitude,
            altitude,
            altitude_accuracy,
            heading,
            speed,
        })
    }

    fn after_load(_: Ref<Self>, _: &mut Loader<'_>) -> Result<(), Refusal> {
        // NB: Nothing else knows of a new one.
        Ok(())
    }
}
