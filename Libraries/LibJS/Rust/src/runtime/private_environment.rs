/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

use ak::Utf16FlyString;
use libgc_api::Trace;
use libsnapshot_rust::Snapshot;

use crate::gc::class::{GcCell, define_cell};
use crate::gc::defer_gc::DeferGc;
use crate::gc::gc_ref_cell::GcRefCell;
use crate::interpreter::vm::Vm;
use crate::layout::cell::{CellHeader, Gc};
pub use crate::layout::environment::PrivateEnvironment;
use crate::layout::member::NullableMember;
use crate::runtime::property_key::PropertyKey;
use crate::runtime::symbol::Symbol;

/// A Private Name, whose private elements are the properties an object stores under its symbol, which nothing outside
/// the engine ever sees.
#[derive(Clone, Trace, Snapshot)]
pub struct PrivateName {
    #[snapshot("identity", with = PrivateSymbol)]
    pub symbol: Gc<Symbol>,
    #[snapshot("[[Description]]")]
    pub description: Utf16FlyString,
}

/// Utf16FlyString::operator==, which compares the raw words of the interned strings. Private names are never empty,
/// the one string the Rust equality also matches by contents.
fn fly_strings_are_equal(lhs: &Utf16FlyString, rhs: &Utf16FlyString) -> bool {
    lhs.raw_identity() == rhs.raw_identity()
}

impl PartialEq for PrivateName {
    fn eq(&self, other: &Self) -> bool {
        self.symbol == other.symbol
    }
}

impl Eq for PrivateName {}

impl core::fmt::Debug for PrivateName {
    fn fmt(&self, formatter: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(
            formatter,
            "PrivateName({:p}, #{})",
            self.symbol.as_ptr(),
            crate::utf16::Utf16View::of_fly_string(&self.description).to_utf8()
        )
    }
}

impl PrivateName {
    /// The key of the name's private elements in the storage of objects.
    pub fn property_key(&self) -> PropertyKey {
        PropertyKey::from_symbol(self.symbol)
    }
}

/// The parts of a private environment the interpreter does not read.
#[derive(Trace)]
pub struct PrivateEnvironmentStorage {
    /// [[Names]]
    private_names: GcRefCell<Vec<PrivateName>>,
}

const _: () = assert!(size_of::<PrivateEnvironment>() == 48);

define_cell!(PrivateEnvironment, Other);

// SAFETY: The outer environment and the names hold all its cells.
libgc_api::trace_fields!(unsafe PrivateEnvironment { outer, storage; untraced: header });

impl PrivateEnvironment {
    /// The constructor, which only NewPrivateEnvironment calls.
    pub(crate) fn create(vm: &Vm, parent: Option<Gc<PrivateEnvironment>>) -> Gc<PrivateEnvironment> {
        vm.heap().allocate(|_| PrivateEnvironment {
            header: CellHeader::for_class(Self::CLASS),
            outer: NullableMember::new(parent),
            storage: PrivateEnvironmentStorage {
                private_names: GcRefCell::new(Vec::new()),
            },
        })
    }

    pub(crate) fn private_names(&self, _: &DeferGc<'_>) -> Vec<PrivateName> {
        self.storage.private_names.borrow().clone()
    }

    pub(crate) fn set_private_names(&self, _: &DeferGc<'_>, private_names: Vec<PrivateName>) {
        self.storage.private_names.replace(private_names);
    }

    fn find_private_name(&self, description: &Utf16FlyString) -> Option<PrivateName> {
        self.storage
            .private_names
            .borrow()
            .iter()
            .find(|private_name| fly_strings_are_equal(&private_name.description, description))
            .cloned()
    }

    pub fn resolve_private_identifier(&self, identifier: &Utf16FlyString) -> PrivateName {
        if let Some(private_name) = self.find_private_name(identifier) {
            return private_name;
        }

        // Note: This verify ensures that we must either have a private name with a matching description
        //       or have an outer environment. Combined this means that we assert that we always return a PrivateName.
        self.outer
            .get()
            .expect("an unresolved private identifier has an outer environment")
            .resolve_private_identifier(identifier)
    }

    pub fn contains_private_identifier(&self, identifier: &Utf16FlyString) -> bool {
        if self.find_private_name(identifier).is_some() {
            return true;
        }

        self.outer
            .get()
            .is_some_and(|outer| outer.contains_private_identifier(identifier))
    }

    pub fn add_private_name(&self, vm: &Vm, description: Utf16FlyString) {
        if self.find_private_name(&description).is_some() {
            return;
        }

        let symbol = Symbol::create_private(vm);
        self.storage
            .private_names
            .borrow_mut(vm)
            .push(PrivateName { symbol, description });
    }

    pub fn outer_environment(&self) -> Option<Gc<PrivateEnvironment>> {
        self.outer.get()
    }
}

struct PrivateSymbol(Gc<Symbol>);

impl libsnapshot_rust::StandsFor<Gc<Symbol>> for PrivateSymbol {
    fn of(field: &Gc<Symbol>, _: &crate::snapshot::Writer<'_>) -> Self {
        Self(*field)
    }

    fn into_field(self, _: &mut crate::snapshot::Loader<'_>) -> Result<Gc<Symbol>, crate::snapshot::Refusal> {
        Ok(self.0)
    }
}

impl libsnapshot_rust::SnapshotField for PrivateSymbol {
    fn wire() -> crate::snapshot::Wire {
        crate::snapshot::Wire::Reference
    }

    fn write(&self, writer: &mut crate::snapshot::Writer<'_>) {
        use crate::snapshot::JsWriter;
        writer.write_cell(self.0.upcast());
    }

    fn read(
        loader: &mut crate::snapshot::Loader<'_>,
        _: &crate::snapshot::Wire,
    ) -> Result<Self, crate::snapshot::Refusal> {
        use crate::snapshot::JsLoader;
        loader
            .read_cell_with_class()?
            .downcast::<Symbol>()
            .filter(|symbol| symbol.is_private())
            .map(Self)
            .ok_or_else(|| crate::snapshot::Refusal::damaged("a private name has no private symbol"))
    }
}
