/*
 * Copyright (c) 2022-2023, networkException <networkexception@serenityos.org>
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

use std::collections::HashMap;
use std::ffi::c_void;
use std::ptr::NonNull;

use ak::Utf16String;
use libjs_rust::api::{DeferGc, Gc, Module, ModuleRequest, Realm, Root, Trace, Utf16View, Vm};
use liburl_rust::Url;
use liburl_rust::url::ExcludeFragment;

use crate::bindings::cpp_cell::CppCell;
use crate::bindings::realm_data::realm_data;
use crate::html::fetching::{OnFetchScriptComplete, settings_object_of_script, url_of_resolved_module};
use crate::html::module_loading::module_type_from_module_request;
use crate::html::scripts::{
    ReferenceToModuleScript, has_module_that_is_yet_to_be_evaluated, javascript_state_of, realm_of_script,
};
use crate::snapshot::Obstacle;
use crate::snapshot::prelude::*;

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
    script: Option<ReferenceToModuleScript>,
}

pub(crate) fn saved_module_map(writer: &mut Writer<'_>, module_map: &ModuleMap) -> Vec<SavedModule> {
    let mut saved = Vec::with_capacity(module_map.len());
    for (location, entry) in module_map {
        let ModuleMapEntry::ModuleScript(script) = entry else {
            writer.refuse("a module that is being fetched");
            continue;
        };
        // NB: One that was only preloaded is fetched again for whoever imports it. If something waits for one, it refers
        //     to it, and says so.
        if has_module_that_is_yet_to_be_evaluated(script.non_null()) {
            continue;
        }
        saved.push(SavedModule {
            url: SavedUrl(location.url.clone()),
            module_type: location.module_type.clone(),
            script: Some(ReferenceToModuleScript(script.clone())),
        });
    }
    // NB: The map gives them in another order each time.
    saved.sort_by_cached_key(|module| {
        (
            module.url.0.serialize(ExcludeFragment::No).to_string(),
            module.module_type.clone(),
        )
    });
    saved
}

/// The URLs of the modules that saved_module_map() leaves out.
pub(crate) fn urls_of_modules_that_were_only_preloaded(vm: &Vm, realm: Gc<Realm>) -> Vec<Utf16String> {
    let realm_data = realm_data(vm, realm);
    let module_map = realm_data.module_map.borrow();
    let preloaded = module_map.iter().filter(|(_, entry)| {
        matches!(entry, ModuleMapEntry::ModuleScript(script) if has_module_that_is_yet_to_be_evaluated(script.non_null()))
    });
    preloaded
        .map(|(location, _)| Utf16String::from_utf8(location.url.serialize(ExcludeFragment::No)))
        .collect()
}

/// Whether script would miss a module script that nothing in the page refers to: it may be about to run.
pub(crate) fn what_would_be_lost_with_module_script(cell: Gc<CellHeader>) -> Option<Obstacle> {
    let script = cell.as_non_null().cast();
    if !has_module_that_is_yet_to_be_evaluated(script) {
        return None;
    }
    let is_preloaded = realm_data(Vm::of_this_thread(), realm_of_script(script))
        .module_map
        .borrow()
        .values()
        .any(|entry| matches!(entry, ModuleMapEntry::ModuleScript(other) if other.non_null() == script));
    (!is_preloaded).then(|| Obstacle::that_passes("a module script that did not run yet"))
}

pub(crate) fn restore_module_map(_: &DeferGc<'_>, module_map: &mut ModuleMap, saved: Vec<SavedModule>) {
    for module in saved {
        let location = ModuleLocationTuple {
            url: module.url.0,
            module_type: module.module_type,
        };
        if let Some(ReferenceToModuleScript(script)) = module.script {
            module_map.insert(location, ModuleMapEntry::ModuleScript(script));
        }
    }
}

/// Whether the script gets the module if it imports what is requested.
pub(crate) fn module_map_has_loaded_module(
    vm: &Vm,
    script: Option<NonNull<c_void>>,
    module_request: &ModuleRequest,
    module: Gc<Module>,
) -> bool {
    let module_of_map = |script| {
        let specifier = Utf16View::of_fly_string(&module_request.module_specifier);
        let location = ModuleLocationTuple {
            url: url_of_resolved_module(vm, script, specifier)?,
            module_type: module_type_from_module_request(module_request),
        };
        let realm = javascript_state_of(script).realm(&settings_object_of_script(script));
        let module_script = module_script_in_module_map(vm, realm, &location)?;
        javascript_state_of(module_script.non_null()).module_record()
    };
    script.and_then(module_of_map).is_some_and(|other| other == module)
}
