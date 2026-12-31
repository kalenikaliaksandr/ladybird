/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! What a window keeps for its script besides its global object.

use core::ffi::c_void;

use libjs_rust::api::{CellHeader, DeferGc, Gc, GcWeak, Promise, Realm, Trace, Vm, WeakMap};
use libsnapshot_rust::SnapshotInParts;
use libweb_rust::dom::bindings::EventTargetCell;

use super::cells::{self, KnownCells};
use super::groups::GROUPS;
use super::parts::EventTargetState;
use super::wrappers::{cell_behind, follow};
use super::{Field, JsLoader, JsWriter, KindByHand, SnapshotField, Stage, Wire, Writer, after_insertion};
use super::{Loader, Refusal, Snapshot, new_realm_for, once_loaded, page_writer, views};
use crate::bindings::global_object::CppWindow;
use crate::bindings::global_object::window_from_global_object;
use crate::bindings::realm_data::{RealmData, realm_data};
use crate::bindings::world::{on_main_thread, with_call_context};
use crate::bindings::world_realms::realms_in_worlds_of_type;
use crate::bindings::wrapper_world::WrapperWorldType;
use crate::css::css::SavedRegisteredProperty;
use crate::html::animation_frame_callbacks::{AnimationFrameCallbacks, SavedAnimationFrameCallbacks};
use crate::html::import_map::SavedImportMap;
use crate::html::module_map::{SavedModule, restore_module_map, saved_module_map};
use crate::html::navigator_mixins::SavedLanguages;
use crate::html::timers::{GlobalTimers, SavedTimers, timers_of};
use crate::html::window::Window;
use crate::html::window_or_worker_global_scope::{global_scope_objects, global_scope_objects_if_any, trusted_types};
use crate::request_idle_callback::idle_callbacks::{SavedIdleCallbacks, WindowIdleCallbacks, idle_callbacks_of};
use crate::trusted_types::trusted_type_policy_factory::SavedTrustedTypePolicyFactory;
use ak::Utf16String;
use libweb_rust::dom::page_snapshot as dom_snapshot;

/// The cell that stands for the window in a file: the one that has the data of its realm.
pub(super) fn cell_of(realm: Gc<Realm>) -> Option<Gc<CellHeader>> {
    realm.embedder_data::<RealmData>().map(Gc::upcast)
}

pub(super) const SCRIPT_OF_AN_EXTENSION: &str =
    "a script of a browser extension, which has a world of its own in the page";

fn refuse_what_is_not_at_rest<T: SnapshotInParts>(writer: &mut Writer<'_>, state: &T) {
    let mut names = Vec::new();
    state.name_what_is_not_at_rest(&mut names);
    for name in names {
        writer.refuse(name);
    }
}

/// Refuses what the realm keeps that has no place in a file yet, unless it is as in a new realm.
pub(super) fn check(writer: &mut Writer<'_>, data: &RealmData) {
    refuse_what_is_not_at_rest::<RealmData>(writer, data);
    let (vm, realm) = (writer.vm(), writer.realm());
    let realms_of_extensions = realms_in_worlds_of_type(vm, writer.defer_gc(), realm, WrapperWorldType::Extension);
    if !realms_of_extensions.is_empty() {
        writer.refuse(SCRIPT_OF_AN_EXTENSION);
    }
    if !data.about_to_be_notified_rejected_promises.borrow().is_empty() {
        writer.refuse("a rejected promise whose event is still to come");
    }
}

/// A field of the record of the window.
pub(super) struct WindowPart {
    pub(super) name: &'static str,
    pub(super) wire: fn() -> Wire,
    pub(super) write: fn(&mut Writer<'_>, &RealmData),
    pub(super) read: fn(&mut Loader<'_>, &Wire) -> Result<(), Refusal>,
}

impl WindowPart {
    /// What the record of a window or of a worker says of the part.
    pub(super) fn field(&self) -> Field {
        let field = Field::new(self.name, (self.wire)());
        match PARTS_ABSENT_BEFORE.iter().find(|(name, _)| *name == self.name) {
            Some((_, why)) => field.absent_before(why),
            None => field,
        }
    }
}

pub(super) fn all_parts() -> impl Iterator<Item = &'static WindowPart> {
    GROUPS.iter().flat_map(|group| group.window_parts)
}

const fn count_of_window_parts() -> usize {
    let (mut count, mut group) = (0, 0);
    while group < GROUPS.len() {
        count += GROUPS[group].window_parts.len();
        group += 1;
    }
    count
}

/// Parts of the window or of a worker that files of older builds do not have, and why the global object of a new realm is
/// right about them.
const PARTS_ABSENT_BEFORE: &[(&str, &str)] = &[
    (
        COPIES_OF_VALUES.name,
        "no page with a script of another world was saved",
    ),
    (
        MIRRORS_OF_PROMISES.name,
        "no page with a script of another world was saved",
    ),
    (
        LANGUAGES.name,
        "the attribute returns another array with the same languages",
    ),
];

pub(super) struct WindowKind;

impl KindByHand for WindowKind {
    const NAME: &'static str = "window";
    const FIELD_COUNT: usize = count_of_window_parts();

    fn fields(fields: &mut Vec<Field>) {
        fields.extend(all_parts().map(WindowPart::field));
    }

    fn write(writer: &mut Writer<'_>, _: Gc<CellHeader>) {
        let data = realm_data(writer.vm(), writer.realm());
        check(writer, &data);
        refuse_what_is_not_at_rest::<Window>(writer, &*window_of(writer.realm()).state());
        for part in all_parts() {
            writer.enter_field(part.name);
            (part.write)(writer, &data);
        }
        writer.enter_field("");
        if super::web_page_snapshot_has_tasks() {
            writer.refuse("a task that is still to run");
        }
    }

    fn make(loader: &mut Loader<'_>) -> Result<Gc<CellHeader>, Refusal> {
        Ok(realm_data(loader.vm(), loader.realm()).upcast())
    }

    fn read_field(_: Gc<CellHeader>, index: usize, loader: &mut Loader<'_>, wire: &Wire) -> Result<(), Refusal> {
        let part = all_parts()
            .nth(index)
            .ok_or_else(|| Refusal::damaged("a window has too many fields"))?;
        (part.read)(loader, wire)
    }
}

/// A WeakMap of the realm that something in it asks for the first time that it needs it.
macro_rules! weak_map_of_realm {
    ($field:ident) => {
        WindowPart {
            name: "",
            wire: Option::<Gc<WeakMap>>::wire,
            write: |writer, data| data.$field.get().write(writer),
            read: |loader, wire| {
                let map = Option::<Gc<WeakMap>>::read(loader, wire)?;
                realm_data(loader.vm(), loader.realm()).$field.set(map);
                Ok(())
            },
        }
    };
}

// NB: Script of the main world reads values and promises of other worlds as well, such as the detail of an event that
//     script of another world made.
const COPIES_OF_VALUES: WindowPart = WindowPart {
    name: "copies of values of other worlds",
    ..weak_map_of_realm!(world_value_clones)
};
const MIRRORS_OF_PROMISES: WindowPart = WindowPart {
    name: "promises that mirror those of other worlds",
    ..weak_map_of_realm!(world_promise_mirrors)
};
const SITES_OF_REQUESTS: WindowPart = WindowPart {
    name: "where requests of an extension were made",
    ..weak_map_of_realm!(extension_request_sites)
};

/// What a window keeps for its script in a world other than the main one. The rest is of its realm in the main world,
/// whichever world asked for it.
pub(super) struct WindowInOtherWorldKind;

impl KindByHand for WindowInOtherWorldKind {
    const NAME: &'static str = "window in another world";
    const FIELD_COUNT: usize = PARTS_IN_OTHER_WORLD.len();

    fn fields(fields: &mut Vec<Field>) {
        fields.extend(PARTS_IN_OTHER_WORLD.iter().map(WindowPart::field));
    }

    fn write(writer: &mut Writer<'_>, _: Gc<CellHeader>) {
        let data = realm_data(writer.vm(), writer.realm());
        if data.page_access_active.get() {
            writer.refuse(SCRIPT_OF_AN_EXTENSION);
        }
        for part in PARTS_IN_OTHER_WORLD {
            writer.enter_field(part.name);
            (part.write)(writer, &data);
        }
    }

    fn make(loader: &mut Loader<'_>) -> Result<Gc<CellHeader>, Refusal> {
        Ok(realm_data(loader.vm(), loader.realm()).upcast())
    }

    fn read_field(_: Gc<CellHeader>, index: usize, loader: &mut Loader<'_>, wire: &Wire) -> Result<(), Refusal> {
        (PARTS_IN_OTHER_WORLD[index].read)(loader, wire)
    }
}

/// What the realm of a window in a world other than the main one keeps for the script there. The maps have weak keys,
/// which are values of the main world and errors of the script.
const PARTS_IN_OTHER_WORLD: &[WindowPart] = &[MODULE_MAP, COPIES_OF_VALUES, MIRRORS_OF_PROMISES, SITES_OF_REQUESTS];

pub(super) fn is_worker(realm: Gc<Realm>) -> bool {
    window_from_global_object(realm.global_object()).is_none()
}

pub(super) fn window_of(realm: Gc<Realm>) -> CppWindow {
    window_from_global_object(realm.global_object()).expect("the page has a window")
}

const MODULE_MAP: WindowPart = WindowPart {
    name: "module map",
    wire: Vec::<SavedModule>::wire,
    write: |writer, data| {
        let modules = saved_module_map(writer, &data.module_map.borrow());
        modules.write(writer);
    },
    read: |loader, wire| {
        let saved = Vec::<SavedModule>::read(loader, wire)?;
        let data = realm_data(loader.vm(), loader.realm());
        restore_module_map(loader.defer_gc(), &mut data.module_map.borrow_mut(loader.vm()), saved);
        Ok(())
    },
};

const LANGUAGES: WindowPart = WindowPart {
    name: "navigator.languages",
    wire: || Wire::optional(SavedLanguages::wire()),
    write: |writer, _| {
        let languages = SavedLanguages::of(writer.vm(), writer.defer_gc(), writer.realm());
        languages.write(writer);
    },
    read: |loader, wire| {
        if let Some(languages) = Option::<SavedLanguages>::read(loader, wire)? {
            languages.restore(loader.vm(), loader.defer_gc(), loader.realm());
        }
        Ok(())
    },
};

/// The parts that belong to no group of their own.
pub(super) const PARTS: &[WindowPart] = &[
    COPIES_OF_VALUES,
    MIRRORS_OF_PROMISES,
    WindowPart {
        name: "animation frame callbacks",
        wire: || Wire::optional(SavedAnimationFrameCallbacks::wire()),
        write: |writer, data| {
            let callbacks = data
                .animation_frame_callbacks
                .get()
                .map(|callbacks| callbacks.saved(writer));
            callbacks.write(writer);
        },
        read: |loader, wire| {
            if let Some(saved) = Option::<SavedAnimationFrameCallbacks>::read(loader, wire)? {
                after_insertion(loader, Stage::Observers, move |loader| {
                    AnimationFrameCallbacks::restore(loader.vm(), loader.defer_gc(), &window_of(loader.realm()), saved);
                    Ok(())
                });
            }
            Ok(())
        },
    },
    WindowPart {
        name: "event target",
        wire: || Wire::optional(EventTargetState::wire()),
        write: |writer, _| {
            let window = window_of(writer.realm());
            EventTargetState::of_target(writer, window.event_target_cell()).write(writer);
        },
        read: |loader, wire| {
            if let Some(state) = Option::<EventTargetState>::read(loader, wire)? {
                after_insertion(loader, Stage::Listeners, move |loader| {
                    let window = window_of(loader.realm());
                    state.restore_to(loader, window.event_target_cell())
                });
            }
            Ok(())
        },
    },
    WindowPart {
        name: "event targets of the window",
        wire: Vec::<OwnedEventTarget>::wire,
        write: |writer, _| {
            let targets = event_targets_of_window(writer);
            targets.write(writer);
        },
        read: |loader, wire| {
            let saved = Vec::<OwnedEventTarget>::read(loader, wire)?;
            if !saved.is_empty() {
                after_insertion(loader, Stage::Listeners, move |loader| {
                    restore_event_targets(loader, saved)
                });
            }
            Ok(())
        },
    },
    WindowPart {
        name: "handles given last",
        wire: GivenHandles::wire,
        write: |writer, data| {
            let document = window_of(writer.realm()).associated_document();
            GivenHandles {
                idle_callback: data.idle_callbacks.get().map_or(0, |callbacks| callbacks.last_handle()),
                // SAFETY: The document is live.
                video_frame_callback: unsafe {
                    web_page_snapshot_video_frame_request_callback_identifier(document.as_ptr())
                },
            }
            .write(writer);
        },
        read: |loader, wire| {
            let handles = GivenHandles::read(loader, wire)?;
            let window = window_of(loader.realm());
            if handles.idle_callback != 0 {
                idle_callbacks_of(loader.vm(), &window).set_last_handle(handles.idle_callback);
            }
            // SAFETY: The document is live.
            unsafe {
                web_page_snapshot_set_video_frame_request_callback_identifier(
                    window.associated_document().as_ptr(),
                    handles.video_frame_callback,
                );
            }
            Ok(())
        },
    },
    WindowPart {
        name: "history.state",
        wire: || Wire::Value,
        write: |writer, _| {
            let history = window_of(writer.realm()).associated_document().history();
            writer.write_value(history.state_for_snapshot());
        },
        read: |loader, _| {
            let state = loader.read_value()?;
            if !state.is_null() {
                after_insertion(loader, Stage::Elements, move |loader| {
                    let history = window_of(loader.realm()).associated_document().history();
                    with_call_context(loader.vm(), loader.realm(), |cx| history.restore_state(cx, state))
                        .then_some(())
                        .ok_or_else(|| Refusal::new("history.state cannot be set"))
                });
            }
            Ok(())
        },
    },
    WindowPart {
        name: "idle callbacks",
        wire: || Wire::optional(SavedIdleCallbacks::wire()),
        write: |writer, data| {
            let idle_callbacks = data.idle_callbacks.get();
            idle_callbacks
                .filter(|callbacks| callbacks.has_callbacks())
                .map(|callbacks| callbacks.saved(writer.defer_gc(), data.timers.get()))
                .write(writer);
        },
        read: |loader, wire| {
            if let Some(saved) = Option::<SavedIdleCallbacks>::read(loader, wire)? {
                let (window, timeouts) = (window_of(loader.realm()), saved.timeouts());
                after_insertion(loader, Stage::Observers, move |loader| {
                    WindowIdleCallbacks::restore(loader.vm(), loader.defer_gc(), &window_of(loader.realm()), saved);
                    Ok(())
                });
                once_loaded(loader, move |vm, _| {
                    timeouts.count_the_time_since_the_page_was_saved(vm, &window);
                });
            }
            Ok(())
        },
    },
    WindowPart {
        name: "import map",
        wire: SavedImportMap::wire,
        write: |writer, data| SavedImportMap::of(data).write(writer),
        read: |loader, wire| {
            SavedImportMap::read(loader, wire)?.restore(&realm_data(loader.vm(), loader.realm()));
            Ok(())
        },
    },
    WindowPart {
        // https://html.spec.whatwg.org/multipage/document-sequences.html#is-popup
        name: "is popup",
        wire: bool::wire,
        write: |writer, _| {
            let browsing_context = window_of(writer.realm()).browsing_context();
            browsing_context
                .is_some_and(|browsing_context| browsing_context.as_browsing_context_ref().is_popup())
                .write(writer);
        },
        read: |loader, wire| {
            let is_popup = bool::read(loader, wire)?;
            if let Some(browsing_context) = window_of(loader.realm()).browsing_context() {
                browsing_context.set_is_popup(is_popup);
            }
            Ok(())
        },
    },
    MODULE_MAP,
    LANGUAGES,
    WindowPart {
        name: "outstanding rejected promises weak set",
        wire: Vec::<GcWeak<Promise>>::wire,
        write: |writer, data| {
            let promises = data.outstanding_rejected_promises_weak_set.borrow();
            let promises = promises.iter().filter_map(GcWeak::get);
            let promises: Vec<_> = promises
                .map(|promise| GcWeak::new(writer.vm().heap(), promise))
                .collect();
            promises.write(writer);
        },
        read: |loader, wire| {
            let promises = Vec::<GcWeak<Promise>>::read(loader, wire)?;
            let data = realm_data(loader.vm(), loader.realm());
            *data.outstanding_rejected_promises_weak_set.borrow_mut() = promises;
            Ok(())
        },
    },
    WindowPart {
        name: "registered custom properties",
        wire: Vec::<SavedRegisteredProperty>::wire,
        write: |writer, _| {
            let document = window_of(writer.realm()).associated_document();
            SavedRegisteredProperty::all_of(writer, &document).write(writer);
        },
        read: |loader, wire| {
            let saved = Vec::<SavedRegisteredProperty>::read(loader, wire)?;
            with_call_context(loader.vm(), loader.realm(), |cx| {
                saved.into_iter().try_for_each(|registered| registered.restore(cx))
            })
        },
    },
    WindowPart {
        // https://html.spec.whatwg.org/multipage/nav-history-apis.html#dom-window-status
        name: "status",
        wire: Utf16String::wire,
        write: |writer, _| {
            let objects = global_scope_objects_if_any(writer.vm(), writer.realm());
            objects
                .map(|objects| objects.status.borrow().clone())
                .unwrap_or_default()
                .write(writer);
        },
        read: |loader, wire| {
            let status = Utf16String::read(loader, wire)?;
            if !status.is_empty() {
                *global_scope_objects(loader.vm(), loader.realm()).status.borrow_mut() = status;
            }
            Ok(())
        },
    },
    WindowPart {
        name: "timers",
        wire: || Wire::optional(SavedTimers::wire()),
        write: |writer, data| {
            let timers = data.timers.get().map(|timers| timers.saved(writer));
            timers.write(writer);
        },
        read: |loader, wire| {
            if let Some(saved) = Option::<SavedTimers>::read(loader, wire)? {
                after_insertion(loader, Stage::Observers, move |loader| {
                    let timers = timers_of(loader.vm(), loader.realm().global_object());
                    GlobalTimers::restore(timers, loader.vm(), loader.defer_gc(), saved)
                });
            }
            Ok(())
        },
    },
    WindowPart {
        name: "trusted type policies",
        wire: || Wire::optional(SavedTrustedTypePolicyFactory::wire()),
        write: |writer, _| {
            let policies = trusted_types(writer.realm().global_object());
            Some(policies.saved()).write(writer);
        },
        read: |loader, wire| {
            if let Some(saved) = Option::<SavedTrustedTypePolicyFactory>::read(loader, wire)? {
                trusted_types(loader.realm().global_object()).restore(saved);
            }
            Ok(())
        },
    },
];

/// What script added to an object that the window has one of, such as `navigation`.
#[derive(Snapshot, Trace)]
struct OwnedEventTarget {
    /// The attributes that lead from the window to the object.
    #[snapshot("way")]
    way: Vec<Utf16String>,
    #[snapshot("event target")]
    state: EventTargetState,
}

/// The event targets that objects of Rust own, by the cells of the objects.
fn event_targets_by_owner(
    vm: &Vm,
    _: &DeferGc<'_>,
    known_cells: &KnownCells<'_>,
) -> Vec<(Gc<CellHeader>, *const EventTargetCell)> {
    let mut targets = Vec::new();
    for cell in known_cells.event_targets() {
        let target: *const EventTargetCell = cell.as_ptr().cast();
        // SAFETY: The name is that of the class of the cell.
        if let Some(owner) = dom_snapshot::owner_of_event_target(on_main_thread(vm), unsafe { &*target }) {
            // SAFETY: An event target keeps its owner alive.
            targets.push((unsafe { Gc::from_non_null(owner.cast()) }, target));
        }
    }
    targets
}

fn event_targets_of_window(writer: &mut Writer<'_>) -> Vec<OwnedEventTarget> {
    let global_object = new_realm_for(writer, writer.realm()).global_object();
    let mut saved = Vec::new();
    for (owner, target) in event_targets_by_owner(writer.vm(), writer.defer_gc(), &cells::known_cells(writer)) {
        let name = super::name_of_cell(owner);
        let way = views::WAYS_FROM_WINDOW.iter().find(|(class, way)| {
            *class == name && follow(writer.vm(), global_object, way).and_then(cell_behind) == Some(owner)
        });
        let Some((_, way)) = way else {
            continue;
        };
        // SAFETY: The target is live.
        if let Some(state) = EventTargetState::of_target(writer, unsafe { &*target }) {
            page_writer(writer).event_targets_of_windows.insert(target);
            saved.push(OwnedEventTarget {
                way: way.iter().map(|attribute| Utf16String::from_utf8(attribute)).collect(),
                state,
            });
        }
    }
    saved.sort_by_key(|target| target.way.iter().map(Utf16String::to_utf8).collect::<Vec<_>>());
    saved
}

fn restore_event_targets(loader: &mut Loader<'_>, saved: Vec<OwnedEventTarget>) -> Result<(), Refusal> {
    let mut owners = Vec::with_capacity(saved.len());
    for target in saved {
        let way: Vec<String> = target.way.iter().map(Utf16String::to_utf8).collect();
        let owner = follow(loader.vm(), loader.realm().global_object(), &way)
            .and_then(cell_behind)
            .ok_or_else(|| Refusal::new(format!("this build has no {}", way.join("."))))?;
        owners.push((owner, target.state));
    }
    let known_cells = KnownCells::walk_over_the_heap(loader.defer_gc());
    let targets = event_targets_by_owner(loader.vm(), loader.defer_gc(), &known_cells);
    for (owner, state) in owners {
        let (_, target) = targets
            .iter()
            .find(|(other, _)| *other == owner)
            .ok_or_else(|| Refusal::new("an object of the window is no event target in this build"))?;
        // SAFETY: The target is live, as its owner is.
        state.restore_to(loader, unsafe { &**target })?;
    }
    Ok(())
}

/// Handles that script got, which must not be given to it a second time.
#[derive(Snapshot)]
struct GivenHandles {
    /// https://w3c.github.io/requestidlecallback/#dfn-idle-callback-identifier
    #[snapshot("idle callback identifier")]
    idle_callback: u32,
    /// https://wicg.github.io/video-rvfc/#video-frame-request-callback-identifier
    #[snapshot("last video frame request callback identifier")]
    video_frame_callback: u32,
}

unsafe extern "C" {
    fn web_page_snapshot_video_frame_request_callback_identifier(document: *mut c_void) -> u32;
    fn web_page_snapshot_set_video_frame_request_callback_identifier(document: *mut c_void, identifier: u32);
}
