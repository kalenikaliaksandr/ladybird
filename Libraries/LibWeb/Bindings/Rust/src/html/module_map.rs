/*
 * Copyright (c) 2022-2023, networkException <networkexception@serenityos.org>
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

use std::collections::HashMap;

use ak::Utf16String;
use libjs_rust::api::{DeferGc, Gc, Realm, Root, Trace, Vm};
use liburl_rust::Url;

use crate::bindings::cpp_cell::CppCell;
use crate::bindings::realm_data::realm_data;
use crate::html::fetching::OnFetchScriptComplete;
use crate::snapshot::prelude::*;
use libjs_rust::api::ForeignCellSlot;

#[derive(Clone, PartialEq, Eq, Hash, Trace)]
pub(crate) struct ModuleLocationTuple {
    #[gc(untraced)]
    pub(crate) url: Url,
    #[gc(untraced)]
    pub(crate) module_type: Utf16String,
}

#[derive(Trace)]
pub(crate) enum ModuleMapEntry {
    ModuleScript(CppCell),
    Callbacks(Vec<OnFetchScriptComplete>),
}

/// https://html.spec.whatwg.org/multipage/webappapis.html#module-map
// A module map is a map keyed by tuples consisting of a URL record and a string. The URL record is the request URL at
// which the module was fetched, and the string indicates the type of the module (e.g. "javascript-or-wasm"). The module
// map's values are either a module script or a list of algorithms (that are waiting for the fetch to complete).
pub(crate) type ModuleMap = HashMap<ModuleLocationTuple, ModuleMapEntry>;

/// The module script that the module map of the realm has for the location, if its fetch completed.
pub(crate) fn module_script_in_module_map(
    vm: &Vm,
    realm: Gc<Realm>,
    location: &ModuleLocationTuple,
) -> Option<CppCell> {
    match realm_data(vm, realm).module_map.borrow().get(location) {
        Some(ModuleMapEntry::ModuleScript(module_script)) => Some(module_script.clone()),
        _ => None,
    }
}

/// The last steps of processing the response of fetching a single module script.
/// https://html.spec.whatwg.org/multipage/webappapis.html#fetch-a-single-module-script
pub(crate) fn complete_fetch(
    vm: &Vm,
    realm: Gc<Realm>,
    location: &ModuleLocationTuple,
    module_script: Option<&CppCell>,
) {
    let entry = {
        let data = realm_data(vm, realm);
        let mut module_map = data.module_map.borrow_mut(vm);

        // 8. Let callbacks be moduleMap[(url, moduleType)].
        // 9. If moduleScript is null, then remove moduleMap[(url, moduleType)]; otherwise set
        //    moduleMap[(url, moduleType)] to moduleScript.
        let entry = Root::new(vm, module_map.remove(location));
        if let Some(module_script) = module_script {
            module_map.insert(location.clone(), ModuleMapEntry::ModuleScript(module_script.clone()));
        }
        entry
    };
    let Some(ModuleMapEntry::Callbacks(callbacks)) = entry.get() else {
        unreachable!("a module script that is being fetched has callbacks in the module map");
    };

    // 10. For each callback of callbacks: run callback given moduleScript.
    for callback in callbacks {
        callback.run(vm, module_script);
    }
}

/// An entry of the module map of a page snapshot.
#[derive(Snapshot, Trace)]
pub(crate) struct SavedModule {
    #[gc(untraced = "a URL holds no cells")]
    #[snapshot("URL")]
    url: SavedUrl,
    #[snapshot("module type")]
    module_type: Utf16String,
    #[snapshot("module script")]
    script: ForeignCellSlot,
}

pub(crate) fn saved_module_map(writer: &mut Writer<'_>, module_map: &ModuleMap) -> Vec<SavedModule> {
    let mut saved = Vec::with_capacity(module_map.len());
    for (location, entry) in module_map {
        let ModuleMapEntry::ModuleScript(script) = entry else {
            writer.refuse("a module that is being fetched");
            continue;
        };
        let slot = ForeignCellSlot::empty();
        // SAFETY: The module map keeps the script alive.
        unsafe { slot.set(Some(script.non_null())) };
        saved.push(SavedModule {
            url: SavedUrl(location.url.clone()),
            module_type: location.module_type.clone(),
            script: slot,
        });
    }
    saved.sort_by(|a, b| a.url.0.serialize_path().cmp(b.url.0.serialize_path()));
    saved
}

pub(crate) fn restore_module_map(_: &DeferGc<'_>, module_map: &mut ModuleMap, saved: Vec<SavedModule>) {
    for module in saved {
        let location = ModuleLocationTuple {
            url: module.url.0,
            module_type: module.module_type,
        };
        if let Some(script) = module.script.get() {
            // SAFETY: The slot has a live script.
            let script = unsafe { CppCell::from_raw(script.as_ptr()) };
            module_map.insert(location, ModuleMapEntry::ModuleScript(script));
        }
    }
}
