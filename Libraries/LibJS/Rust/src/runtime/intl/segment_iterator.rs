/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

use crate::snapshot::JsLoader;
use core::cell::{Cell, RefCell};

use ak::Utf16String;
use libgc_api::Trace;
use libsnapshot_rust::Snapshot;

use crate::gc::class::{ExternalMemorySize, Finalize, GcCell, define_cell};
use crate::interpreter::vm::Vm;
use crate::layout::cell::Gc;
use crate::layout::member::RecordedCell;
use crate::layout::object::Object;
use crate::runtime::intl::segments::Segments;
use crate::runtime::object::MayInterfereWithIndexedPropertyAccess;
use crate::runtime::realm::Realm;
use crate::snapshot::{ExtraState, Loader, Refusal, SnapshotField, Wire, Writer};
use crate::unicode::intl as unicode;
use crate::utf16::Utf16View;

/// 19.6 Segment Iterator Objects, https://tc39.es/ecma402/#sec-segment-iterator-objects
#[repr(C)]
#[derive(Trace, Snapshot)]
#[snapshot(kind = "Intl.SegmentIterator", after = SegmentIterator::make_loaded_segmenter)]
pub struct SegmentIterator {
    base: Object,
    #[gc(untraced)]
    #[snapshot(made_again = "ICU's segmenter is made again")]
    iterating_segmenter: RefCell<Option<unicode::Segmenter>>, // [[IteratingSegmenter]]
    /// The object that has the [[IteratedString]].
    #[snapshot("segments")]
    segments: RecordedCell<Gc<Segments>>,
    #[gc(untraced)]
    #[snapshot(made_again = "only loading uses it")]
    next_index_to_load: Cell<usize>,
}

define_cell!(
    SegmentIterator,
    Object,
    extends: [Object],
    finalize: finalize,
    external_memory_size: external_memory_size
);

impl Finalize for SegmentIterator {
    fn finalize(&self) {
        drop(self.iterating_segmenter.replace(None));
    }
}

impl ExternalMemorySize for SegmentIterator {
    fn external_memory_size(&self) -> usize {
        self.iterating_segmenter
            .borrow()
            .as_ref()
            .map_or(0, unicode::Segmenter::memory_size)
    }
}

impl SegmentIterator {
    /// Makes the ICU segmenter of an iterator of a snapshot and moves it to where it was.
    fn make_loaded_segmenter(&self, loader: &mut Loader<'_>) -> Result<(), Refusal> {
        let mut segmenter = self.segments().segmenter().clone_segmenter();
        segmenter.set_segmented_text(Utf16View::of_string(&self.iterated_string()));
        let index = self.next_index_to_load.get();
        if index != 0 && segmenter.next_boundary(index - 1, unicode::Inclusive::No) != Some(index) {
            return Err(Refusal::new(
                "this build segments a text differently that an iterator is in",
            ));
        }
        loader.vm().heap().did_allocate_external_memory(segmenter.memory_size());
        self.iterating_segmenter.replace(Some(segmenter));
        Ok(())
    }

    // 19.6.1 CreateSegmentIterator ( segmenter, string ), https://tc39.es/ecma402/#sec-createsegmentiterator
    /// `segmenter` is a copy of the ICU segmenter of `segments`, which the Segment Iterator owns.
    pub fn create(
        vm: &Vm,
        realm: Gc<Realm>,
        mut segmenter: unicode::Segmenter,
        segments: Gc<Segments>,
    ) -> Gc<SegmentIterator> {
        // 1. Let internalSlotsList be « [[IteratingSegmenter]], [[IteratedString]], [[IteratedStringNextSegmentCodeUnitIndex]] ».
        // 2. Let iterator be OrdinaryObjectCreate(%IntlSegmentIteratorPrototype%, internalSlotsList).
        // 3. Set iterator.[[IteratingSegmenter]] to segmenter.
        // 4. Set iterator.[[IteratedString]] to string.
        // 5. Set iterator.[[IteratedStringNextSegmentCodeUnitIndex]] to 0.
        // 6. Return iterator.
        segmenter.set_segmented_text(Utf16View::of_string(&segments.segments_string()));
        vm.heap().did_allocate_external_memory(segmenter.memory_size());
        realm.create_object(vm, |_| SegmentIterator {
            base: Object::new_with_prototype(
                vm,
                Self::CLASS,
                realm,
                Some(realm.intrinsics().intl_segment_iterator_prototype()),
                MayInterfereWithIndexedPropertyAccess::No,
            ),
            iterating_segmenter: RefCell::new(Some(segmenter)),
            segments: RecordedCell::new(segments),
            next_index_to_load: Cell::new(0),
        })
    }

    pub fn iterating_segmenter(&self) -> &RefCell<Option<unicode::Segmenter>> {
        &self.iterating_segmenter
    }

    pub fn iterated_string(&self) -> Utf16String {
        self.segments().segments_string()
    }

    pub fn iterated_string_next_segment_code_unit_index(&self) -> usize {
        self.iterating_segmenter
            .borrow_mut()
            .as_mut()
            .expect("a Segment Iterator has an ICU segmenter")
            .current_boundary()
    }

    pub fn segments(&self) -> Gc<Segments> {
        self.segments.get()
    }
}

impl ExtraState for SegmentIterator {
    const NAME: &'static str = "[[IteratedStringNextSegmentCodeUnitIndex]]";

    fn wire() -> Wire {
        Wire::Unsigned
    }

    fn write(&self, writer: &mut Writer<'_>) {
        writer.write_unsigned(self.iterated_string_next_segment_code_unit_index() as u64);
    }

    fn read(&self, loader: &mut Loader<'_>, wire: &Wire) -> Result<(), Refusal> {
        self.next_index_to_load.set(usize::read(loader, wire)?);
        Ok(())
    }
}
