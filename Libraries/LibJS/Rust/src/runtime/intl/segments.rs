/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

use crate::snapshot::JsLoader;
use core::cell::RefCell;

use ak::Utf16String;
use libgc_api::Trace;
use libsnapshot_rust::Snapshot;

use crate::gc::class::{ExternalMemorySize, Finalize, GcCell, define_cell};
use crate::interpreter::vm::Vm;
use crate::layout::cell::Gc;
use crate::layout::member::RecordedCell;
use crate::layout::object::Object;
use crate::runtime::intl::segmenter::Segmenter;
use crate::runtime::object::MayInterfereWithIndexedPropertyAccess;
use crate::runtime::primitive_string::PrimitiveString;
use crate::runtime::realm::Realm;
use crate::snapshot::{Loader, Refusal};
use crate::unicode::intl as unicode;

/// 19.5 Segments Objects, https://tc39.es/ecma402/#sec-segments-objects
#[repr(C)]
#[derive(Trace, Snapshot)]
#[snapshot(kind = "Intl.Segments", after = Segments::make_loaded_segmenter)]
pub struct Segments {
    base: Object,
    #[gc(untraced)]
    #[snapshot(made_again = "ICU's segmenter is made again")]
    segments_segmenter: RefCell<Option<unicode::Segmenter>>,
    #[snapshot("[[SegmentsSegmenter]]")]
    segmenter: RecordedCell<Gc<Segmenter>>, // [[SegmentsSegmenter]]
    #[snapshot("[[SegmentsString]]")]
    segments_string_value: RecordedCell<Gc<PrimitiveString>>, // [[SegmentsString]]
}

define_cell!(
    Segments,
    Object,
    extends: [Object],
    finalize: finalize,
    external_memory_size: external_memory_size
);

impl Finalize for Segments {
    fn finalize(&self) {
        drop(self.segments_segmenter.replace(None));
    }
}

impl ExternalMemorySize for Segments {
    fn external_memory_size(&self) -> usize {
        self.segments_segmenter
            .borrow()
            .as_ref()
            .map_or(0, unicode::Segmenter::memory_size)
    }
}

impl Segments {
    pub fn segmenter(&self) -> Gc<Segmenter> {
        self.segmenter.get()
    }

    #[allow(clippy::unnecessary_wraps, reason = "what runs after a load may refuse")]
    fn make_loaded_segmenter(&self, loader: &mut Loader<'_>) -> Result<(), Refusal> {
        let icu_segmenter = icu_segmenter_for(self.segmenter.get(), self.segments_string_value.get());
        loader
            .vm()
            .heap()
            .did_allocate_external_memory(icu_segmenter.memory_size());
        self.segments_segmenter.replace(Some(icu_segmenter));
        Ok(())
    }

    // 19.5.1 CreateSegmentsObject ( segmenter, string ), https://tc39.es/ecma402/#sec-createsegmentsobject
    pub fn create(vm: &Vm, realm: Gc<Realm>, segmenter: Gc<Segmenter>, string: Gc<PrimitiveString>) -> Gc<Segments> {
        // 1. Let internalSlotsList be « [[SegmentsSegmenter]], [[SegmentsString]] ».
        // 2. Let segments be OrdinaryObjectCreate(%IntlSegmentsPrototype%, internalSlotsList).
        // 3. Set segments.[[SegmentsSegmenter]] to segmenter.
        // 4. Set segments.[[SegmentsString]] to string.
        // 5. Return segments.
        let icu_segmenter = icu_segmenter_for(segmenter, string);
        vm.heap().did_allocate_external_memory(icu_segmenter.memory_size());
        realm.create_object(vm, |_| Segments {
            base: Object::new_with_prototype(
                vm,
                Self::CLASS,
                realm,
                Some(realm.intrinsics().intl_segments_prototype()),
                MayInterfereWithIndexedPropertyAccess::No,
            ),
            segments_segmenter: RefCell::new(Some(icu_segmenter)),
            segmenter: RecordedCell::new(segmenter),
            segments_string_value: RecordedCell::new(string),
        })
    }

    pub fn segments_segmenter(&self) -> &RefCell<Option<unicode::Segmenter>> {
        &self.segments_segmenter
    }

    /// A copy of the ICU segmenter, as Unicode::Segmenter::clone() makes it.
    pub fn clone_segments_segmenter(&self) -> unicode::Segmenter {
        self.segments_segmenter
            .borrow()
            .as_ref()
            .expect("a Segments object has an ICU segmenter")
            .clone_segmenter()
    }

    pub fn segments_primitive_string(&self) -> Gc<PrimitiveString> {
        self.segments_string_value.get()
    }

    pub fn segments_string(&self) -> Utf16String {
        self.segments_string_value.get().utf16_string()
    }
}

/// A copy of the ICU segmenter of an Intl.Segmenter, for `string`.
fn icu_segmenter_for(segmenter: Gc<Segmenter>, string: Gc<PrimitiveString>) -> unicode::Segmenter {
    let mut icu_segmenter = segmenter.clone_segmenter();
    icu_segmenter.set_segmented_text(string.utf16_string_view());
    icu_segmenter
}
