/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! The dedicated workers of a page, https://html.spec.whatwg.org/multipage/workers.html
//!
//! A worker has an agent, so a thread and a heap, of its own. It writes and loads itself as a file of its own, which the
//! record of its Worker object has. Workers of workers are the same, one level deeper.
//!
//! An owner and each of its workers have a meeting. To save a page, its workers are called first and rest, and only when
//! all of them do, the first one is written: so a message between two agents is either in the queue of the port that it
//! is for, or not sent yet. They go on once the page is written. To load a page, each worker is started with the state
//! that it goes on from, says when it has that, and waits until all of the page is loaded: then no script has run if
//! anything is refused.
//!
//! The files have one thing in common, the numbers of the channels between ports of different agents.

use core::cell::RefCell;
use core::ffi::c_void;
use std::collections::HashMap;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use ak::Utf16String;
use libjs_rust::api::snapshot::{self, Kept};
use libjs_rust::api::{DeferGc, MarkedVec, PropertyKey, Realm, Vm};
use liburl_rust::RustUrl;
use liburl_rust::url::ExcludeFragment;
use libweb_rust::dom::bindings::EventTargetCell;
use libweb_rust::dom::page_snapshot as dom_snapshot;
use libweb_rust::html::environments::EnvironmentSettingsObjectAlgorithms;

use super::fields::SavedBytes;
use super::groups::{GROUPS, object};
use super::navigations::Navigations;
use super::parts::EventTargetState;
use super::prelude::*;
use super::window::{self, WindowPart};
use super::{EMBEDDER, PageWindow, PageWriter, cells, interfaces, leftovers, wrappers};
use crate::bindings::cpp_cell::CppCell;
use crate::bindings::environment_settings_object::settings_object_of_realm;
use crate::bindings::global_object::{window_from_global_object, worker_global_scope_from_global_object};
use crate::bindings::interface::{Ref, cell_into_abi, with_temporary_execution_context};
use crate::bindings::lent_string::LentUtf16String;
use crate::bindings::realm_data::{RealmData, realm_data};
use crate::bindings::world::on_main_thread;
use crate::bindings::world_realms::realm_of_world_for_worker;
use crate::bindings::wrapper_world::extension_world;
use crate::fetch::request::RequestCredentials;
use crate::html::animation_frame_callbacks::{AnimationFrameCallbacks, SavedAnimationFrameCallbacks};
use crate::html::message_port::{MessagePort, count_of_wakes_on_their_way};
use crate::html::port_channel::PortChannelEnd;
use crate::html::worker::{Worker, WorkerType};
use crate::html::worker_global_scope::{WorkerGlobalScope, WorkerGlobalScopeRef};
use crate::navigation_timing::performance_timing::estimated_monotonic_time_of_the_unix_epoch;
use crate::service_worker::service_worker_container::active_service_worker_of;

unsafe extern "C" {
    /// What tells the workers of a process apart, or 0 for one that has ended or is a shared worker.
    fn web_page_snapshot_token_of_worker(agent: *mut c_void) -> u64;
    /// Has the worker come to the meeting, a share of which this takes over.
    fn web_page_snapshot_call_worker(agent: *mut c_void, meeting: *const c_void);
    fn web_page_snapshot_describe_worker(
        agent: *mut c_void,
        context: *mut c_void,
        on_worker: unsafe extern "C" fn(*mut c_void, &RustUrl, LentUtf16String<'_>, WorkerType, RequestCredentials),
    );
    /// As web_html_run_a_worker() for a dedicated worker, with the meeting that has its state, a share of which this takes
    /// over.
    fn web_page_snapshot_run_worker(
        worker: *mut c_void,
        url: &RustUrl,
        outside_settings: *mut c_void,
        outside_port: *mut c_void,
        name: Utf16String,
        r#type: WorkerType,
        credentials: RequestCredentials,
        meeting: *const c_void,
    ) -> *mut c_void;
    /// How many events that other threads and processes sent wait for this thread, besides the one that runs now.
    safe fn web_page_snapshot_waiting_event_count() -> usize;
    /// Waits until the browser process has all messages of the agent, and what it sent before is here. Returns whether some
    /// of that is still to be handled.
    fn web_page_snapshot_has_unhandled_messages_of_browser_process(settings_object: *mut c_void) -> bool;
}

/// How long an owner waits for a worker to rest. One that has something to do for longer is asked again with the next try.
const LIMIT_TO_REST: Duration = Duration::from_millis(500);
/// How long a worker of a saved page may take to be there, which includes the start of its thread.
const LIMIT_TO_LOAD: Duration = Duration::from_secs(30);

pub(super) const WORKER_IS_BUSY: &str = "a worker that has something to do";
pub(super) const SOMETHING_IS_ON_ITS_WAY: &str = "something that may be on its way between a page and its workers";

super::fields::named_values!(WorkerType {
    WorkerType::Classic => "classic",
    WorkerType::Module => "module",
});

/// What a worker says about itself, which crosses between its thread and that of its owner.
#[derive(Clone, Snapshot)]
struct SavedAgent {
    #[snapshot("url")]
    url: SavedBytes,
    /// The status and the headers of the response that the worker's policies come from.
    #[snapshot("response status")]
    status: u16,
    #[snapshot("response headers")]
    headers: Vec<(SavedBytes, SavedBytes)>,
    /// In milliseconds since the Unix epoch.
    #[snapshot("time origin")]
    time_origin: f64,
    /// Whether the registration that matches the URL has to give it a service worker again. A worker whose script is not
    /// from the network has that of its owner.
    #[snapshot("is controlled by a service worker of its own")]
    has_own_controller: bool,
    /// What the realm of the worker leads to, as a file of its own.
    #[snapshot("realm")]
    file: SavedBytes,
}

/// A worker that runs, and the values that its Worker was made with.
#[derive(Snapshot)]
pub(crate) struct SavedRunningWorker {
    #[snapshot("constructor url")]
    constructor_url: SavedBytes,
    #[snapshot("type")]
    r#type: WorkerType,
    #[snapshot("credentials")]
    credentials: RequestCredentials,
    #[snapshot("name")]
    name: Utf16String,
    #[snapshot("worker global scope")]
    agent: SavedAgent,
}

/// The numbers that the channels between the agents of a page have in its file, as the ends of them are written.
#[derive(Default)]
struct WrittenChannels(Mutex<Vec<WrittenChannel>>);

struct WrittenChannel {
    address: usize,
    is_end_written: [bool; 2],
}

/// The channels of a page that is loaded, by number: the end that waits for its port, or None once both have theirs.
#[derive(Default)]
struct LoadedChannels(Mutex<HashMap<u64, Option<PortChannelEnd>>>);

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// What the page is written or loaded with, which all of its agents share.
#[derive(Clone)]
enum Purpose {
    ToSave(Arc<WrittenChannels>),
    ToLoad(Arc<LoadedChannels>, Arc<SavedAgent>),
}

enum Progress {
    /// The worker has not come yet.
    Called,
    IsBusy,
    Rests,
    IsToBeWritten,
    Written(Result<SavedAgent, String>),
    /// The worker is loaded, or says why not, and waits.
    Loaded(Result<(), String>),
    /// The worker goes on. One of a page that is refused never does: its objects may have no state, so it stands still
    /// until the process ends.
    IsOver,
}

struct Meeting {
    purpose: Purpose,
    progress: Mutex<Progress>,
    has_changed: Condvar,
}

impl Meeting {
    fn new(purpose: Purpose) -> Arc<Self> {
        Arc::new(Self {
            purpose,
            progress: Mutex::new(Progress::Called),
            has_changed: Condvar::new(),
        })
    }

    /// Says how far it is, unless the meeting is over.
    fn set(&self, progress: Progress) {
        let mut current = lock(&self.progress);
        if !matches!(*current, Progress::IsOver) {
            *current = progress;
            self.has_changed.notify_all();
        }
    }

    /// Waits until it is further, and tells whether it is within the limit.
    fn wait_while(
        &self,
        limit: Option<Instant>,
        condition: impl Fn(&Progress) -> bool,
    ) -> Option<MutexGuard<'_, Progress>> {
        let mut progress = lock(&self.progress);
        while condition(&progress) {
            progress = match limit {
                None => self.has_changed.wait(progress).unwrap_or_else(PoisonError::into_inner),
                Some(limit) => {
                    let left = limit.checked_duration_since(Instant::now())?;
                    let waited = self.has_changed.wait_timeout(progress, left);
                    waited.unwrap_or_else(PoisonError::into_inner).0
                }
            };
        }
        Some(progress)
    }

    fn wait_until_over(&self) {
        self.wait_while(None, |progress| !matches!(progress, Progress::IsOver));
    }
}

/// # Safety
///
/// `meeting` must be a share that Arc::into_raw() gave and that is not taken back yet.
unsafe fn meeting_of<'a>(meeting: *const c_void) -> &'a Meeting {
    // SAFETY: Guaranteed by the caller.
    unsafe { &*meeting.cast::<Meeting>() }
}

/// The workers of an agent that all rest, and go on when this is dropped.
struct RestingWorkers {
    workers: Vec<(u64, Arc<Meeting>)>,
}

impl Drop for RestingWorkers {
    fn drop(&mut self) {
        for (_, meeting) in &self.workers {
            meeting.set(Progress::IsOver);
        }
    }
}

impl RestingWorkers {
    /// Calls the workers of the realm, or of all windows of its page, and waits until they rest, and theirs. None if one of
    /// them has something to do.
    fn call(vm: &Vm, realm: Gc<Realm>, channels: &Arc<WrittenChannels>) -> Option<Self> {
        let page_of =
            |realm: Gc<Realm>| window_from_global_object(realm.global_object()).map(|window| window.page_id());
        let agents = MarkedVec::new(vm);
        cells::for_each_cell(&mut |cell| {
            if interfaces::is_of_interface::<Worker>(cell) {
                let worker = object::<Worker>(cell);
                if page_of(worker.realm()) == page_of(realm)
                    && let Some(agent) = worker.agent()
                {
                    agents.push(agent);
                }
            }
        });
        let mut resting = Self { workers: Vec::new() };
        for agent in agents.values().iter() {
            // SAFETY: The agent is live, and the share is given away once.
            unsafe {
                let token = web_page_snapshot_token_of_worker(agent.as_ptr());
                if token != 0 {
                    let meeting = Meeting::new(Purpose::ToSave(channels.clone()));
                    web_page_snapshot_call_worker(agent.as_ptr(), Arc::into_raw(meeting.clone()).cast());
                    resting.workers.push((token, meeting));
                }
            }
        }
        let limit = Instant::now() + LIMIT_TO_REST;
        let all_rest = resting.workers.iter().all(|(_, meeting)| {
            let progress = meeting.wait_while(Some(limit), |progress| matches!(progress, Progress::Called));
            matches!(progress.as_deref(), Some(Progress::Rests))
        });
        all_rest.then_some(resting)
    }

    /// Has all of them write themselves, each on its own thread.
    fn write(&self) -> Vec<(u64, Result<SavedAgent, String>)> {
        for (_, meeting) in &self.workers {
            meeting.set(Progress::IsToBeWritten);
        }
        let mut written = Vec::with_capacity(self.workers.len());
        for (token, meeting) in &self.workers {
            let progress = meeting.wait_while(None, |progress| matches!(progress, Progress::IsToBeWritten));
            if let Some(mut progress) = progress
                && let Progress::Written(result) = &mut *progress
            {
                written.push((*token, core::mem::replace(result, Err(String::new()))));
            }
        }
        written
    }
}

/// What the agent of this thread keeps while it is written.
struct Saving {
    channels: Arc<WrittenChannels>,
    /// Whether another agent of the page sent this one something that is not in the queue of a port: an exception that a
    /// worker reports, or a message of a BroadcastChannel, which goes by way of the browser process.
    is_something_on_its_way: bool,
    /// None if one of them has something to do. A record takes the one that it is about.
    workers: Option<Vec<(u64, Result<SavedAgent, String>)>>,
}

/// What the agent of this thread keeps while it is loaded.
struct Loading {
    channels: Arc<LoadedChannels>,
    /// Workers whose records are read, by the addresses of their outside ports.
    to_start: Vec<(usize, SavedRunningWorker)>,
    started: Vec<Arc<Meeting>>,
}

thread_local! {
    static SAVING: RefCell<Option<Saving>> = const { RefCell::new(None) };
    static LOADING: RefCell<Option<Loading>> = const { RefCell::new(None) };
}

/// Writes the agent of a page while all of its workers rest. `ask_browser_process` has to wait for an answer: what this agent
/// sent before is there then for the workers, which ask as well before they write themselves.
pub(super) fn while_workers_rest<T, A, E>(
    vm: &Vm,
    realm: Gc<Realm>,
    ask_browser_process: impl FnOnce() -> Result<A, E>,
    write: impl FnOnce(A) -> Result<T, E>,
) -> Result<T, E> {
    let channels = Arc::default();
    let resting = RestingWorkers::call(vm, realm, &channels);
    let has_resting_workers = resting.as_ref().is_some_and(|resting| !resting.workers.is_empty());
    // NB: This is before the question to the browser process, which can leave an event of its own.
    let is_something_on_its_way = has_resting_workers && is_event_waiting();
    let answer = ask_browser_process()?;
    let workers = resting.as_ref().map(RestingWorkers::write);
    SAVING.set(Some(Saving {
        channels,
        is_something_on_its_way,
        workers,
    }));
    let result = write(answer);
    SAVING.set(None);
    drop(resting);
    result
}

/// Whether an event waits for the thread, besides those that only wake a port. The messages of a port are in its channel.
fn is_event_waiting() -> bool {
    // NB: Other threads post wakes meanwhile. One that is not counted here only leads to another try.
    let wakes = count_of_wakes_on_their_way();
    web_page_snapshot_waiting_event_count().cast_signed() > wakes
}

/// What an agent sent before it asked this is there for every agent that asks after it. A page asks with Navigations.
fn has_unhandled_messages_of_browser_process(realm: Gc<Realm>) -> bool {
    let settings_object = settings_object_of_realm(Vm::of_this_thread(), realm);
    // SAFETY: The settings object is live.
    unsafe { web_page_snapshot_has_unhandled_messages_of_browser_process(settings_object.as_ptr()) }
}

/// Refuses an agent one of whose workers has something to do, or that something is on its way to.
fn check_workers(writer: &mut Writer<'_>) {
    let (is_something_on_its_way, is_busy) = SAVING.with_borrow(|saving| {
        saving.as_ref().map_or((false, false), |saving| {
            (saving.is_something_on_its_way, saving.workers.is_none())
        })
    });
    if is_busy {
        writer.refuse(WORKER_IS_BUSY);
    }
    if is_something_on_its_way {
        writer.refuse(SOMETHING_IS_ON_ITS_WAY);
    }
}

/// Does what check_workers() does, and refuses the page if a channel leads out of it.
pub(super) fn check_page(writer: &mut Writer<'_>) {
    check_workers(writer);
    let leads_out = SAVING.with_borrow(|saving| {
        saving.as_ref().is_some_and(|saving| {
            let channels = lock(&saving.channels.0);
            saving.workers.is_some() && channels.iter().any(|channel| channel.is_end_written != [true, true])
        })
    });
    if leads_out {
        writer.refuse("MessagePort: its other end is not in the page");
    }
}

/// The number of the channel that the end is one of, while a page is written.
pub(crate) fn number_of_channel(end: &PortChannelEnd) -> Option<u64> {
    let (address, side) = end.address_of_channel_and_side();
    SAVING.with_borrow(|saving| {
        let mut channels = lock(&saving.as_ref()?.channels.0);
        let number = match channels.iter().position(|channel| channel.address == address) {
            Some(number) => number,
            None => {
                channels.push(WrittenChannel {
                    address,
                    is_end_written: [false; 2],
                });
                channels.len() - 1
            }
        };
        channels[number].is_end_written[side] = true;
        Some(number as u64)
    })
}

/// An end of the channel with the number, while a page is loaded. There are two.
pub(crate) fn take_end_of_channel(number: u64) -> Option<PortChannelEnd> {
    use std::collections::hash_map::Entry;
    LOADING.with_borrow(|loading| match lock(&loading.as_ref()?.channels.0).entry(number) {
        Entry::Occupied(mut entry) => entry.get_mut().take(),
        Entry::Vacant(entry) => {
            let (end, other_end) = PortChannelEnd::create_pair();
            entry.insert(Some(other_end));
            Some(end)
        }
    })
}

/// Whether a Worker owns the event target.
pub(crate) fn is_event_target_of_worker(vm: &Vm, target: &EventTargetCell) -> bool {
    let owner = dom_snapshot::owner_of_event_target(on_main_thread(vm), target);
    // SAFETY: An event target keeps its owner alive.
    owner.is_some_and(|owner| interfaces::is_of_interface::<Worker>(unsafe { Gc::from_non_null(owner.cast()) }))
}

/// The worker that the agent runs, or None if it has ended.
pub(crate) fn saved_running_worker(writer: &mut Writer<'_>, agent: &CppCell) -> Option<SavedRunningWorker> {
    unsafe extern "C" fn on_worker(
        context: *mut c_void,
        url: &RustUrl,
        name: LentUtf16String<'_>,
        r#type: WorkerType,
        credentials: RequestCredentials,
    ) {
        // SAFETY: The context is the Option below, and LibWeb lends a valid URL.
        unsafe {
            let url = url.to_url().serialize(ExcludeFragment::No).as_bytes().to_vec();
            *context.cast::<Option<(SavedBytes, Utf16String, WorkerType, RequestCredentials)>>() =
                Some((SavedBytes(url), name.to_utf16_string(), r#type, credentials));
        }
    }
    // SAFETY: The agent is live.
    let token = unsafe { web_page_snapshot_token_of_worker(agent.as_ptr()) };
    if token == 0 || writer.is_searching() {
        return None;
    }
    let written = SAVING.with_borrow_mut(|saving| {
        let workers = saving.as_mut()?.workers.as_mut()?;
        let index = workers.iter().position(|(other, _)| *other == token)?;
        Some(workers.swap_remove(index).1)
    });
    let agent_state = match written {
        // NB: check_page() refuses the page then.
        None => return None,
        Some(Err(refusals)) => {
            for line in refusals.lines() {
                match line.strip_prefix(leftovers::HELD) {
                    Some(way) => leftovers::HELD_IN_WORKERS
                        .with_borrow_mut(|held| *held += &format!("{}in a worker: {way}\n", leftovers::HELD)),
                    None => writer.refuse(format!("in a worker: {line}")),
                }
            }
            return None;
        }
        Some(Ok(state)) => state,
    };
    let mut described: Option<(SavedBytes, Utf16String, WorkerType, RequestCredentials)> = None;
    // SAFETY: The agent is live, and the description outlives the call.
    unsafe { web_page_snapshot_describe_worker(agent.as_ptr(), (&raw mut described).cast(), on_worker) };
    let (constructor_url, name, r#type, credentials) = described?;
    Some(SavedRunningWorker {
        constructor_url,
        r#type,
        credentials,
        name,
        agent: agent_state,
    })
}

/// Keeps the worker until start() has its Worker, which has the outside port.
pub(crate) fn start_later(outside_port: Ref<MessagePort>, worker: SavedRunningWorker) {
    LOADING.with_borrow_mut(|loading| {
        let loading = loading.as_mut().expect("a Worker is read while a page is loaded");
        loading.to_start.push((outside_port.as_ptr().addr(), worker));
    });
}

/// Starts the worker that start_later() keeps, if there is one, and returns the WorkerAgentParent that runs it.
pub(crate) fn start(
    loader: &mut Loader<'_>,
    worker: &EventTargetCell,
    outside_port: Ref<MessagePort>,
) -> Result<Option<CppCell>, Refusal> {
    let (saved, channels) = LOADING.with_borrow_mut(|loading| {
        let loading = loading.as_mut().expect("a Worker is loaded while a page is loaded");
        let index = loading
            .to_start
            .iter()
            .position(|(port, _)| *port == outside_port.as_ptr().addr());
        (
            index.map(|index| loading.to_start.swap_remove(index).1),
            loading.channels.clone(),
        )
    });
    let Some(saved) = saved else {
        return Ok(None);
    };
    let url = parse_url(&saved.constructor_url)?;
    parse_url(&saved.agent.url)?;
    let meeting = Meeting::new(Purpose::ToLoad(channels, Arc::new(saved.agent)));
    // SAFETY: The event target, the settings object and the port are live, the URL is lent for the call, LibWeb takes the
    //         name and the share over, and returns a live WorkerAgentParent.
    let agent = unsafe {
        CppCell::from_raw(web_page_snapshot_run_worker(
            core::ptr::from_ref(worker).cast_mut().cast(),
            &RustUrl::from_url(&url),
            settings_object_of_realm(loader.vm(), loader.realm()).as_ptr(),
            cell_into_abi(outside_port),
            saved.name,
            saved.r#type,
            saved.credentials,
            Arc::into_raw(meeting.clone()).cast(),
        ))
    };
    LOADING.with_borrow_mut(|loading| {
        if let Some(loading) = loading {
            loading.started.push(meeting);
        }
    });
    Ok(Some(agent))
}

fn parse_url(url: &SavedBytes) -> Result<liburl_rust::Url, Refusal> {
    let text = String::from_utf8_lossy(&url.0);
    liburl_rust::basic_parse(&*text, liburl_rust::BasicParseOptions::new())
        .ok_or_else(|| Refusal::damaged("the URL of a worker is none"))
}

/// What a worker is refused for, a refusal in each line.
fn refusals_in_worker(refusals: &str) -> Vec<Refusal> {
    let refusals = refusals
        .lines()
        .map(|refusal| Refusal::new(format!("in a worker: {refusal}")));
    refusals.collect()
}

/// Loads an agent with its workers, and has those go on if `goes_on` says so, which is asked once all of them are loaded.
/// Returns what `load` did if they go on.
fn while_workers_load<T>(
    channels: Arc<LoadedChannels>,
    load: impl FnOnce() -> Result<T, Vec<Refusal>>,
    goes_on: impl FnOnce(Result<(), Vec<Refusal>>) -> bool,
) -> Option<T> {
    LOADING.set(Some(Loading {
        channels,
        to_start: Vec::new(),
        started: Vec::new(),
    }));
    let loaded = load();
    let started = LOADING.take().map_or_else(Vec::new, |loading| loading.started);
    let mut agent = None;
    let loaded = loaded.and_then(|loaded| {
        agent = Some(loaded);
        let limit = Instant::now() + LIMIT_TO_LOAD;
        for meeting in &started {
            let progress = meeting.wait_while(Some(limit), |progress| matches!(progress, Progress::Called));
            match progress.as_deref() {
                Some(Progress::Loaded(Ok(()))) => {}
                Some(Progress::Loaded(Err(refusals))) => {
                    return Err(refusals_in_worker(refusals));
                }
                _ => return Err(vec![Refusal::new("a worker that does not start")]),
            }
        }
        Ok(())
    });
    if !goes_on(loaded) {
        return None;
    }
    for meeting in started {
        meeting.set(Progress::IsOver);
    }
    agent
}

/// Loads the agent of a page, and its workers.
pub(super) fn load_page_with_workers<T>(load: impl FnOnce() -> Result<T, Vec<Refusal>>) -> Result<T, Vec<Refusal>> {
    let channels: Arc<LoadedChannels> = Arc::default();
    let mut result = Ok(());
    let agent = while_workers_load(channels.clone(), load, |loaded| {
        result = loaded.and_then(|()| {
            let has_lone_end = lock(&channels.0).values().any(Option::is_some);
            if has_lone_end {
                Err(vec![Refusal::damaged("a channel has one end")])
            } else {
                Ok(())
            }
        });
        result.is_ok()
    });
    result.map(|()| agent.expect("the workers go on"))
}

// What a worker does, on its own thread.

fn write_worker(vm: &Vm, global_scope: WorkerGlobalScopeRef) -> Result<SavedAgent, String> {
    snapshot::set_embedder(&EMBEDDER);
    leftovers::forget_the_refused_cells();
    let settings_object = global_scope.relevant_settings_object();
    let realm = settings_object.realm();
    let Some((status, headers)) = global_scope.response_for_snapshot() else {
        return Err("the response of the script is not known".to_string());
    };
    if let Some(what) = snapshot::what_keeps_agent_from_a_snapshot(vm) {
        return Err(what.to_string());
    }
    let world = extension_world(vm, &super::world_to_compare_with());
    let new_realm = super::while_making_realm_to_compare_with(|| realm_of_world_for_worker(vm, world, realm));
    let write = || {
        snapshot::write_realm_with(
            vm,
            realm,
            &|_| new_realm,
            |writer| {
                let defer_gc = writer.defer_gc();
                let window = PageWindow {
                    realm,
                    new_realm,
                    document: None,
                    is_restricted_by_the_browser_process: false,
                };
                let state = PageWriter::new(defer_gc, window, Navigations::default());
                writer.js_mut().embedder_state = Kept::new::<PageWriter<'static>>(defer_gc, state);
                writer.enter_field("kept alive by a standard");
                for cell in leftovers::objects_kept_by_standards(writer) {
                    writer.reference(cell);
                }
                writer.enter_field("changed by script");
                for object in wrappers::changed_views(writer) {
                    writer.reference(object.upcast());
                }
                writer.enter_field("the worker");
                if let Some(cell) = window::cell_of(realm) {
                    writer.reference(cell);
                }
            },
            |writer| {
                check_workers(writer);
                leftovers::refuse_what_nobody_decided_about(writer);
                super::forget_realms_to_compare_with(writer);
            },
        )
    };
    let file = with_temporary_execution_context(new_realm, write);
    let EnvironmentSettingsObjectAlgorithms::Worker(algorithms) = settings_object.core().algorithms() else {
        unreachable!("the settings object is that of a worker");
    };
    Ok(SavedAgent {
        url: SavedBytes(global_scope.url().serialize(ExcludeFragment::No).as_bytes().to_vec()),
        status,
        headers: headers
            .into_iter()
            .map(|header| (SavedBytes(header.name), SavedBytes(header.value)))
            .collect(),
        has_own_controller: matches!(global_scope.url().scheme(), "http" | "https")
            && active_service_worker_of(realm).is_some(),
        time_origin: algorithms.unsafe_worker_creation_time - estimated_monotonic_time_of_the_unix_epoch(),
        file: SavedBytes(
            file.map_err(|refusals| super::list_of(&refusals) + &leftovers::describe_what_holds_the_refused_cells())?,
        ),
    })
}

/// Rests until the owner of the worker goes on, and writes the worker if the owner says so.
///
/// # Safety
///
/// `meeting` must be a share of a live meeting, and `global_scope` a live WorkerGlobalScope of this thread. Nothing further
/// up the stack may hold a cell that is not rooted.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn web_page_snapshot_rest(meeting: *const c_void, global_scope: *mut c_void) {
    // SAFETY: Guaranteed by the caller.
    let (meeting, global_scope) = unsafe { (meeting_of(meeting), WorkerGlobalScope::of(global_scope)) };
    let Purpose::ToSave(channels) = &meeting.purpose else {
        return;
    };
    if global_scope.is_closing() {
        return meeting.set(Progress::IsBusy);
    }
    let vm = Vm::of_this_thread();
    let realm = global_scope.relevant_settings_object().realm();
    let Some(resting) = RestingWorkers::call(vm, realm, channels) else {
        return meeting.set(Progress::IsBusy);
    };
    // NB: This is before the question to the browser process, which can leave an event of its own.
    let is_event_waiting = is_event_waiting();
    has_unhandled_messages_of_browser_process(realm);
    meeting.set(Progress::Rests);
    let progress = meeting.wait_while(None, |progress| matches!(progress, Progress::Rests));
    let is_to_be_written = matches!(progress.as_deref(), Some(Progress::IsToBeWritten));
    drop(progress);
    if !is_to_be_written {
        return;
    }
    SAVING.set(Some(Saving {
        channels: channels.clone(),
        // NB: All agents of the page rest by now, so what they sent is here.
        is_something_on_its_way: is_event_waiting || has_unhandled_messages_of_browser_process(realm),
        workers: Some(resting.write()),
    }));
    let written = write_worker(vm, global_scope);
    SAVING.set(None);
    meeting.set(Progress::Written(written));
    meeting.wait_until_over();
    drop(resting);
}

/// # Safety
///
/// `meeting` must be a share of a live meeting.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn web_page_snapshot_worker_is_busy(meeting: *const c_void) {
    // SAFETY: Guaranteed by the caller.
    unsafe { meeting_of(meeting) }.set(Progress::IsBusy);
}

/// Takes back a share of a meeting.
///
/// # Safety
///
/// `meeting` must be a share that this module gave away, which is not used again.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn web_page_snapshot_leave_meeting(meeting: *const c_void) {
    // SAFETY: Guaranteed by the caller.
    drop(unsafe { Arc::from_raw(meeting.cast::<Meeting>()) });
}

/// Lends what the global scope of a saved worker is set up with.
///
/// # Safety
///
/// `meeting` must be a share of a live meeting for loading, and the functions must be safe to call with `context`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn web_page_snapshot_lend_saved_worker(
    meeting: *const c_void,
    context: *mut c_void,
    on_worker: unsafe extern "C" fn(*mut c_void, &RustUrl, u16, f64, bool),
    on_header: unsafe extern "C" fn(*mut c_void, ak::Span<'_, u8>, ak::Span<'_, u8>),
) {
    // SAFETY: Guaranteed by the caller.
    let Purpose::ToLoad(_, saved) = &(unsafe { meeting_of(meeting) }).purpose else {
        return;
    };
    // NB: start() parsed it before.
    let Ok(url) = parse_url(&saved.url) else {
        return;
    };
    let creation_time = saved.time_origin + estimated_monotonic_time_of_the_unix_epoch();
    // SAFETY: Guaranteed by the caller.
    unsafe {
        on_worker(
            context,
            &RustUrl::from_url(&url),
            saved.status,
            creation_time,
            saved.has_own_controller,
        );
        for (name, value) in &saved.headers {
            on_header(context, ak::Span::new(&name.0), ak::Span::new(&value.0));
        }
    }
}

/// Gives the worker, in whose realm no script ran, its saved state, and waits until its owner goes on, which it does not if
/// something of the page is refused. Returns false if there is no saved state.
///
/// # Safety
///
/// `meeting` must be a share of a live meeting for loading, and `global_scope` a live WorkerGlobalScope of this thread.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn web_page_snapshot_load_worker(meeting: *const c_void, global_scope: *mut c_void) -> bool {
    // SAFETY: Guaranteed by the caller.
    let (meeting, global_scope) = unsafe { (meeting_of(meeting), WorkerGlobalScope::of(global_scope)) };
    let Purpose::ToLoad(channels, saved) = &meeting.purpose else {
        return false;
    };
    snapshot::set_embedder(&EMBEDDER);
    let vm = Vm::of_this_thread();
    let realm = global_scope.relevant_settings_object().realm();
    // NB: The steps can have cells that nothing else keeps alive, so the deferral lasts until they ran.
    let loaded = DeferGc::scope_that_a_failure_never_ends(vm, |defer_gc| {
        let state = while_workers_load(
            channels.clone(),
            || super::load_agent(vm, defer_gc, realm, &saved.file.0),
            |loaded| {
                meeting.set(Progress::Loaded(loaded.map_err(|refusals| super::list_of(&refusals))));
                meeting.wait_until_over();
                true
            },
        );
        super::run_steps_once_loaded(vm, realm, state.ok_or(())?);
        Ok::<_, ()>(())
    });
    loaded.is_ok()
}

// The record of the global scope, which the data of its realm stands for.

/// Refuses a file that has what no worker has, before anything asks the worker for its document.
pub(super) fn check_kinds(loader: &Loader<'_>) -> Result<(), Refusal> {
    let is_there = |kind| loader.section_number(kind).is_some();
    if is_there(&super::NODE) || is_there(&super::WINDOW) {
        return Err(Refusal::damaged("a worker has a document"));
    }
    let global_object = loader.realm().global_object();
    for interface in interfaces::interfaces().filter(|interface| interface.wrap.is_some()) {
        let name = interface.kind.name;
        // NB: An interface with [LegacyNamespace] is a property of the namespace object.
        let is_exposed = || {
            let way: Vec<_> = name.split('.').collect();
            let (interface, namespaces) = way.split_last()?;
            let object = super::wrappers::follow(loader.vm(), global_object, namespaces)?;
            object
                .has_own_property(loader.vm(), &PropertyKey::from_utf8(interface))
                .ok()
        };
        if is_there(&interface.kind) && !is_exposed().unwrap_or(false) {
            return Err(Refusal::new(format!("a worker of this build has no {name}")));
        }
    }
    Ok(())
}

fn global_scope_of(realm: Gc<Realm>) -> WorkerGlobalScopeRef {
    worker_global_scope_from_global_object(realm.global_object()).expect("the global object is that of a worker")
}

/// The parts of a window that a worker has as well.
const PARTS_AS_OF_WINDOWS: &[&str] = &[
    "event targets of the window",
    "fetch() calls whose connection is lost",
    "locks",
    "module map",
    "outstanding rejected promises weak set",
    "performance entries",
    "service workers",
    "streams that script waits for the network with",
    "timers",
    "trusted type policies",
];

/// The parts of a window that a worker has none of, or has in another way, see PARTS.
const PARTS_OF_WINDOWS_ONLY: &[&str] = &[
    "animation frame callbacks",
    "close watcher manager",
    "event target",
    "event timing",
    "fullscreen and pointer lock",
    "geolocation",
    "handles given last",
    "history.state",
    "idle callbacks",
    "import map",
    "media devices",
    "media session",
    "order of observers",
    "paint timing",
    "registered custom properties",
    "restrictions",
    "requests for passkeys with conditional mediation",
    "status",
    "storage areas",
    "style sheets of extensions",
    "user activation",
];

/// The parts of a window that no worker of a file has something of, so that a worker which has is refused.
// FIXME: Only a page can tell the browser process of a blob URL that it had.
const PARTS_THAT_ARE_EMPTY_IN_WORKERS: &[&str] = &["blob URL store"];

/// Refuses what the worker has of parts that its record has no place for.
fn check_other_parts(writer: &mut Writer<'_>, data: &RealmData) {
    for part in window::all_parts() {
        if is_as_of_windows(part.name) || PARTS_OF_WINDOWS_ONLY.contains(&part.name) {
            continue;
        }
        if !PARTS_THAT_ARE_EMPTY_IN_WORKERS.contains(&part.name) {
            writer.refuse(format!("the {} of a worker, which nobody decided about", part.name));
            continue;
        }
        let written = writer.write_apart(|writer| (part.write)(writer, data));
        // NB: An empty list and nothing at all are written as zero.
        if written.bytes.iter().any(|byte| *byte != 0) {
            writer.refuse(format!("the {} of a worker, which is not in snapshots yet", part.name));
        }
    }
}

fn parts() -> impl Iterator<Item = &'static WindowPart> {
    PARTS
        .iter()
        .chain(window::all_parts().filter(|part| is_as_of_windows(part.name)))
}

const fn is_same(a: &str, b: &str) -> bool {
    let (a, b) = (a.as_bytes(), b.as_bytes());
    let mut index = 0;
    while index < a.len() && index < b.len() && a[index] == b[index] {
        index += 1;
    }
    index == a.len() && index == b.len()
}

const fn is_as_of_windows(name: &str) -> bool {
    let mut index = 0;
    while index < PARTS_AS_OF_WINDOWS.len() {
        if is_same(PARTS_AS_OF_WINDOWS[index], name) {
            return true;
        }
        index += 1;
    }
    false
}

const fn count_of_parts() -> usize {
    let (mut count, mut group) = (PARTS.len(), 0);
    while group < GROUPS.len() {
        let mut part = 0;
        while part < GROUPS[group].window_parts.len() {
            count += is_as_of_windows(GROUPS[group].window_parts[part].name) as usize;
            part += 1;
        }
        group += 1;
    }
    count
}

pub(super) struct WorkerGlobalScopeKind;

impl KindByHand for WorkerGlobalScopeKind {
    const NAME: &'static str = "worker global scope";
    const FIELD_COUNT: usize = count_of_parts();

    fn fields(fields: &mut Vec<Field>) {
        fields.extend(parts().map(WindowPart::field));
    }

    fn write(writer: &mut Writer<'_>, _: Gc<CellHeader>) {
        let data = realm_data(writer.vm(), writer.realm());
        window::check(writer, &data);
        check_other_parts(writer, &data);
        for part in parts() {
            writer.enter_field(part.name);
            (part.write)(writer, &data);
        }
    }

    fn make(loader: &mut Loader<'_>) -> Result<Gc<CellHeader>, Refusal> {
        if worker_global_scope_from_global_object(loader.realm().global_object()).is_none() {
            return Err(Refusal::damaged("a window has the record of a worker"));
        }
        Ok(realm_data(loader.vm(), loader.realm()).upcast())
    }

    fn read_field(_: Gc<CellHeader>, index: usize, loader: &mut Loader<'_>, wire: &Wire) -> Result<(), Refusal> {
        let part = parts()
            .nth(index)
            .ok_or_else(|| Refusal::damaged("a worker has too many fields"))?;
        (part.read)(loader, wire)
    }
}

const PARTS: &[WindowPart] = &[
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
                    AnimationFrameCallbacks::restore_of_worker(
                        loader.vm(),
                        loader.defer_gc(),
                        global_scope_of(loader.realm()),
                        saved,
                    );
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
            let global_scope = global_scope_of(writer.realm());
            EventTargetState::of_target(writer, global_scope.event_target().cell()).write(writer);
        },
        read: |loader, wire| {
            if let Some(state) = Option::<EventTargetState>::read(loader, wire)? {
                after_insertion(loader, Stage::Listeners, move |loader| {
                    let global_scope = global_scope_of(loader.realm());
                    state.restore_to(loader, global_scope.event_target().cell())
                });
            }
            Ok(())
        },
    },
    WindowPart {
        name: "inside port",
        wire: || Wire::Reference,
        write: |writer, _| global_scope_of(writer.realm()).internal_port().write(writer),
        read: |loader, wire| {
            let port = Ref::<MessagePort>::read(loader, wire)?;
            global_scope_of(loader.realm()).set_internal_port(port);
            Ok(())
        },
    },
];
