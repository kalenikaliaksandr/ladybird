/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! The dedicated and shared workers of a page, https://html.spec.whatwg.org/multipage/workers.html
//!
//! A worker has an agent, so a thread and a heap, of its own. It writes and loads itself as a file of its own, which the
//! record of its Worker object has. Workers of workers are the same, one level deeper.
//!
//! A shared worker goes on while a page of it is away, so the page only has what it takes to join it again. A copy of a page
//! that goes on is for the case that all of the browser is gone: there the state of the worker is in the record of the
//! first SharedWorker of the page that leads to it, and only a page that is its only owner can have such a copy.
//!
//! An owner and each of its workers have a meeting. To save a page, its workers are called first and rest, and only when
//! all of them do, the first one is written: so a message between two agents is either in the queue of the port that it
//! is for, or not sent yet. They go on once the page is written. To load a page, each worker is started with the state
//! that it goes on from, says when it has that, and waits until all of the page is loaded: then no script has run if
//! anything is refused.
//!
//! The files have one thing in common, the numbers of the channels between ports of different agents. A channel whose
//! other end is in none of the files leads out of the page. The page stands still once it is written, and hands the end
//! over with what came for it since, so that no message is lost or is there twice. The browser process keeps it.

use core::cell::RefCell;
use core::ffi::c_void;
use core::ptr::NonNull;
use std::collections::HashMap;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use ak::Utf16String;
use libgc_api::ForeignCellRoot;
use libipc_rust::DecodeError;
use libjs_rust::api::snapshot::{self, Kept};
use libjs_rust::api::{CellRoot, DeferGc, EmbedderCell, MarkedVec, PropertyKey, Realm, Vm, wrappable_of};
use liburl_rust::RustUrl;
use liburl_rust::url::ExcludeFragment;
use libweb_rust::dom::bindings::EventTargetCell;
use libweb_rust::dom::page_snapshot as dom_snapshot;
use libweb_rust::html::environments::EnvironmentSettingsObjectAlgorithms;

use super::Obstacle;
use super::groups::{GROUPS, object};
use super::navigations::Navigations;
use super::parts::EventTargetState;
use super::prelude::*;
use super::window::{self, WindowPart};
use super::{EMBEDDER, PageWindow, PageWriter, cells, interfaces, leftovers, wrappers};
use crate::bindings::cpp_cell::CppCell;
use crate::bindings::environment_settings_object::settings_object_of_realm;
use crate::bindings::global_object::{window_from_global_object, worker_global_scope_from_global_object};
use crate::bindings::interface::{Ref, Wrapped, cell_into_abi, with_temporary_execution_context};
use crate::bindings::lent_string::LentUtf16String;
use crate::bindings::realm_data::{RealmData, realm_data};
use crate::bindings::world::on_main_thread;
use crate::bindings::world_realms::realm_of_world_for_worker;
use crate::fetch::request::RequestCredentials;
use crate::html::animation_frame_callbacks::{AnimationFrameCallbacks, SavedAnimationFrameCallbacks};
use crate::html::broadcast_channel::open_channels_of_agent;
use crate::html::message_port::{HandedOverPort, MessagePort, count_of_wakes_on_their_way};
use crate::html::port_channel::PortChannelEnd;
use crate::html::shared_worker::SharedWorker;
use crate::html::worker::{Worker, WorkerType, web_html_terminate_worker_agent};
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
        on_worker: unsafe extern "C" fn(
            *mut c_void,
            &RustUrl,
            LentUtf16String<'_>,
            WorkerType,
            RequestCredentials,
            bool,
        ),
    );
    /// As web_html_run_a_worker(), for a dedicated worker if `of_saved_page` is No. This takes over a share of the meeting
    /// that has the state of the worker, which is null for a shared worker that does not bring its state.
    fn web_page_snapshot_run_worker(
        worker: *mut c_void,
        url: &RustUrl,
        outside_settings: *mut c_void,
        outside_port: *mut c_void,
        name: Utf16String,
        r#type: WorkerType,
        credentials: RequestCredentials,
        extended_lifetime: bool,
        of_saved_page: SharedWorkerOfSavedPage,
        meeting: *const c_void,
    ) -> *mut c_void;
    /// What tells the shared workers of all pages apart, or 0 for one that has ended.
    fn web_page_snapshot_id_of_shared_worker(agent: *mut c_void) -> u64;
    /// Asks the browser process whether nothing keeps the worker once the page is gone.
    fn web_page_snapshot_ends_shared_worker_with_page(agent: *mut c_void) -> bool;
    fn web_page_snapshot_is_shared_worker_still_to_be_connected(agent: *mut c_void) -> bool;
    /// As web_page_snapshot_call_worker(). Returns false for a worker of another process.
    fn web_page_snapshot_call_shared_worker(agent: *mut c_void, meeting: *const c_void) -> bool;
    /// How many events that other threads and processes sent wait for this thread, besides the one that runs now.
    safe fn web_page_snapshot_waiting_event_count() -> usize;
    /// Waits until the browser process has all messages of the agent, and what it sent before is here. Returns whether some
    /// of that is still to be handled.
    fn web_page_snapshot_has_unhandled_messages_of_browser_process(settings_object: *mut c_void) -> bool;
}

/// NB: The values are those of the enumeration in LibWebCommon/HTML/WorkerTypes.h.
#[repr(u8)]
#[derive(Clone, Copy)]
enum SharedWorkerOfSavedPage {
    No = 0,
    BringsState = 1,
    JoinsOtherOfPage = 2,
    WentOnWithoutPage = 3,
}

/// How long an owner waits for a worker to rest. One that has something to do for longer is asked again with the next try.
const LIMIT_TO_REST: Duration = Duration::from_millis(500);
/// How long a worker of a saved page may take to be there, which includes the start of its thread.
const LIMIT_TO_LOAD: Duration = Duration::from_secs(30);

pub(super) const WORKER_IS_BUSY: &str = "a worker that has something to do";
pub(super) const SOMETHING_IS_ON_ITS_WAY: &str = "something that may be on its way between a page and its workers";
const SHARED_WORKER_GOES_ON: &str = "SharedWorker: one whose worker goes on without the page";
const SHARED_WORKER_IS_ELSEWHERE: &str = "SharedWorker: one whose worker runs in another process";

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

/// A shared worker that goes on without the page, by what the page finds it with again.
#[derive(Snapshot)]
struct SavedWorkerOutsideOfPage {
    #[snapshot("constructor url")]
    constructor_url: SavedBytes,
    #[snapshot("type")]
    r#type: WorkerType,
    #[snapshot("credentials")]
    credentials: RequestCredentials,
    #[snapshot("name")]
    name: Utf16String,
    #[snapshot("extended lifetime")]
    extended_lifetime: bool,
}

/// The worker of a SharedWorker. Those of a page that lead to the same one have the same number.
#[derive(Snapshot)]
pub(crate) struct SavedSharedWorkerOfPage {
    #[snapshot("number")]
    number: u64,
    /// Only the first one has it.
    #[snapshot("worker")]
    worker: Option<SavedRunningWorker>,
    #[snapshot("worker that goes on without the page")]
    outside_worker: Option<SavedWorkerOutsideOfPage>,
}

/// What all agents of a page have in common while it is written, and stands still afterwards.
struct WrittenChannels {
    /// Whether a channel may lead out of the page.
    may_lead_out: bool,
    /// By the numbers that they have in the file.
    channels: Mutex<Vec<WrittenChannel>>,
    /// The ends of the channels that lead out, by number, on their way from their ports or back.
    ends_that_lead_out: Mutex<HashMap<u64, HandedOverPort>>,
    broadcast_channels_of_workers: Mutex<Vec<OpenBroadcastChannel>>,
}

/// A BroadcastChannel that is not closed, by its storage key and its name.
pub(super) type OpenBroadcastChannel = (String, Vec<u16>);

struct WrittenChannel {
    /// None for an end that has no other one in this process.
    address: Option<usize>,
    is_end_written: [bool; 2],
    is_handed_over: bool,
}

impl WrittenChannels {
    fn new(may_lead_out: bool) -> Arc<Self> {
        Arc::new(Self {
            may_lead_out,
            channels: Mutex::default(),
            ends_that_lead_out: Mutex::default(),
            broadcast_channels_of_workers: Mutex::default(),
        })
    }

    fn leads_out(&self, number: u64) -> bool {
        lock(&self.channels)[number as usize].is_end_written != [true, true]
    }

    fn one_leads_out(&self) -> bool {
        lock(&self.channels)
            .iter()
            .any(|channel| channel.is_end_written != [true, true])
    }
}

/// What a page that is loaded had to do with others.
pub(super) struct OutsideOfPage {
    /// The ends of the channels that lead out of the page, with what came since they were handed over.
    pub(super) ends_that_lead_out: HashMap<u64, HandedOverPort>,
    /// Whether the page rather finds its databases and shared workers closed than is refused, if they are gone.
    pub(super) goes_on_without_what_is_gone: bool,
}

/// The channels of a page that is loaded, by number.
struct LoadedChannels {
    /// The end that waits for its port, or None once both have theirs.
    inside: Mutex<HashMap<u64, Option<PortChannelEnd>>>,
    /// Those that lead out of the page and have no port yet.
    ends_that_lead_out: Mutex<HashMap<u64, HandedOverPort>>,
    /// What stands for the ports outside of a shared worker with a file of its own, until it is certain that it goes on.
    stand_ins_for_outside_ports: Mutex<HashMap<u64, PortChannelEnd>>,
    goes_on_without_what_is_gone: bool,
}

impl LoadedChannels {
    fn new(outside: OutsideOfPage) -> Arc<Self> {
        Arc::new(Self {
            inside: Mutex::default(),
            ends_that_lead_out: Mutex::new(outside.ends_that_lead_out),
            stand_ins_for_outside_ports: Mutex::default(),
            goes_on_without_what_is_gone: outside.goes_on_without_what_is_gone,
        })
    }

    /// Those of a shared worker with a file of its own, by the numbers of the ones that lead out of it.
    fn with_stand_ins(numbers_of_outside_ports: &[u64]) -> Arc<Self> {
        let channels = numbers_of_outside_ports.iter().map(|number| {
            let (end, stand_in) = PortChannelEnd::create_pair();
            ((*number, Some(end)), (*number, stand_in))
        });
        let (inside, stand_ins) = channels.unzip();
        Arc::new(Self {
            inside: Mutex::new(inside),
            ends_that_lead_out: Mutex::default(),
            stand_ins_for_outside_ports: Mutex::new(stand_ins),
            goes_on_without_what_is_gone: false,
        })
    }

    /// Has the ports outside take the places of what stands for them. One that is not among them is gone.
    fn replace_stand_ins(&self, outside_ports: HashMap<u64, HandedOverPort>) -> Result<(), DecodeError> {
        let mut stand_ins = core::mem::take(&mut *lock(&self.stand_ins_for_outside_ports));
        for (number, port) in outside_ports {
            let (messages, transport) = port.into_messages_and_transport()?;
            if let Some(stand_in) = stand_ins.remove(&number) {
                stand_in.give_way_to_port_elsewhere(messages, transport);
            }
        }
        Ok(())
    }

    /// Refuses a file that has not both ends of a channel, or not the one that was handed over.
    fn check_ends(&self) -> Result<(), Vec<Refusal>> {
        if self.goes_on_without_what_is_gone {
            // NB: The other end was in a shared worker that is not loaded. The port finds its channel closed.
            lock(&self.inside).retain(|_, end| end.is_none());
        }
        let has_lone_end = lock(&self.inside).values().any(Option::is_some);
        if has_lone_end || !lock(&self.ends_that_lead_out).is_empty() {
            return Err(vec![Refusal::damaged("a channel has one end")]);
        }
        Ok(())
    }
}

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
    Written(Result<SavedAgent, WhyNotWritten>),
    IsToHandPortsOver,
    HasHandedPortsOver,
    /// The worker is loaded, or says why not, and waits.
    Loaded(Result<(), String>),
    /// The worker goes on, or ends with the page that it belongs to. One of a page that is refused while it is loaded does
    /// neither: its objects may have no state, so it stands still until the process ends.
    IsOver {
        goes_on: bool,
    },
}

struct Meeting {
    purpose: Purpose,
    /// Whether the worker has a file of its own, which no channel leads out of besides those that were handed over.
    has_own_file: bool,
    /// Whether nobody comes to the meeting, so that the worker goes on as soon as it is loaded.
    is_without_owner: bool,
    progress: Mutex<Progress>,
    has_changed: Condvar,
}

impl Meeting {
    fn new(purpose: Purpose) -> Arc<Self> {
        Self::of_worker(purpose, false, false)
    }

    fn of_worker(purpose: Purpose, has_own_file: bool, is_without_owner: bool) -> Arc<Self> {
        Arc::new(Self {
            purpose,
            has_own_file,
            is_without_owner,
            progress: Mutex::new(Progress::Called),
            has_changed: Condvar::new(),
        })
    }

    /// Says how far it is, unless the meeting is over.
    fn set(&self, progress: Progress) {
        let mut current = lock(&self.progress);
        if !matches!(*current, Progress::IsOver { .. }) {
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

    /// Whether the worker goes on, once its owner knows.
    fn wait_until_over(&self) -> bool {
        let progress = self.wait_while(None, |progress| !matches!(progress, Progress::IsOver { .. }));
        matches!(progress.as_deref(), Some(Progress::IsOver { goes_on: true }))
    }
}

/// # Safety
///
/// `meeting` must be a share that Arc::into_raw() gave and that is not taken back yet.
unsafe fn meeting_of<'a>(meeting: *const c_void) -> &'a Meeting {
    // SAFETY: Guaranteed by the caller.
    unsafe { &*meeting.cast::<Meeting>() }
}

/// What tells the workers of a process apart.
#[derive(Clone, Copy, PartialEq, Eq)]
enum WorkerId {
    Dedicated(u64),
    Shared(u64),
}

/// The workers of an agent that all rest, and go on when this is dropped.
#[derive(Default)]
struct RestingWorkers {
    workers: Vec<(WorkerId, Arc<Meeting>)>,
}

/// The id of the shared worker, or None if it has ended.
fn id_of_shared_worker(agent: &CppCell) -> Option<u64> {
    // SAFETY: The agent is live.
    let id = unsafe { web_page_snapshot_id_of_shared_worker(agent.as_ptr()) };
    (id != 0).then_some(id)
}

pub(crate) fn is_shared_worker_running(agent: &CppCell) -> bool {
    id_of_shared_worker(agent).is_some()
}

impl Drop for RestingWorkers {
    fn drop(&mut self) {
        for (_, meeting) in &self.workers {
            meeting.set(Progress::IsOver { goes_on: true });
        }
    }
}

impl RestingWorkers {
    fn end(self) {
        for (_, meeting) in &self.workers {
            meeting.set(Progress::IsOver { goes_on: false });
        }
    }

    fn hand_ports_over(&self) {
        for (_, meeting) in &self.workers {
            meeting.set(Progress::IsToHandPortsOver);
        }
        for (_, meeting) in &self.workers {
            meeting.wait_while(None, |progress| matches!(progress, Progress::IsToHandPortsOver));
        }
    }

    /// Calls the workers of the realm, or of all windows of its page, and waits until they rest, and theirs. Returns why
    /// they do not if one of them has something to do, or a shared worker goes on although it is to be in the file.
    fn call(vm: &Vm, realm: Gc<Realm>, channels: &Arc<WrittenChannels>) -> Result<Self, Obstacle> {
        let page_of =
            |realm: Gc<Realm>| window_from_global_object(realm.global_object()).map(|window| window.page_id());
        let agents = MarkedVec::new(vm);
        let agents_of_shared_workers = MarkedVec::new(vm);
        cells::for_each_cell(&mut |cell| {
            if interfaces::is_of_interface::<Worker>(cell) {
                let worker = object::<Worker>(cell);
                if page_of(worker.realm()) == page_of(realm)
                    && let Some(agent) = worker.agent()
                {
                    agents.push(agent);
                }
            } else if interfaces::is_of_interface::<SharedWorker>(cell) {
                let worker = object::<SharedWorker>(cell);
                if page_of(worker.realm()) == page_of(realm)
                    && let Some(agent) = worker.agent()
                {
                    agents_of_shared_workers.push(agent);
                }
            }
        });
        let mut resting = Self::default();
        for agent in agents_of_shared_workers.values().iter() {
            resting.call_shared_worker(agent, channels)?;
        }
        for agent in agents.values().iter() {
            // SAFETY: The agent is live, and the share is given away once.
            unsafe {
                let token = web_page_snapshot_token_of_worker(agent.as_ptr());
                if token != 0 {
                    let meeting = Meeting::new(Purpose::ToSave(channels.clone()));
                    web_page_snapshot_call_worker(agent.as_ptr(), Arc::into_raw(meeting.clone()).cast());
                    resting.workers.push((WorkerId::Dedicated(token), meeting));
                }
            }
        }
        let limit = Instant::now() + LIMIT_TO_REST;
        let all_rest = resting.workers.iter().all(|(_, meeting)| {
            let progress = meeting.wait_while(Some(limit), |progress| matches!(progress, Progress::Called));
            matches!(progress.as_deref(), Some(Progress::Rests))
        });
        all_rest
            .then_some(resting)
            .ok_or_else(|| Obstacle::that_passes(WORKER_IS_BUSY))
    }

    fn call_shared_worker(&mut self, agent: &CppCell, channels: &Arc<WrittenChannels>) -> Result<(), Obstacle> {
        let Some(id) = id_of_shared_worker(agent) else {
            return Ok(());
        };
        // SAFETY: The agent is live, and the share is given away once.
        unsafe {
            if web_page_snapshot_is_shared_worker_still_to_be_connected(agent.as_ptr()) {
                return Err(Obstacle::that_passes(WORKER_IS_BUSY));
            }
            if channels.may_lead_out {
                return Ok(());
            }
            if self.workers.iter().any(|(other, _)| *other == WorkerId::Shared(id)) {
                return Ok(());
            }
            if !web_page_snapshot_ends_shared_worker_with_page(agent.as_ptr()) {
                return Err(SHARED_WORKER_GOES_ON.into());
            }
            let meeting = Meeting::new(Purpose::ToSave(channels.clone()));
            if !web_page_snapshot_call_shared_worker(agent.as_ptr(), Arc::into_raw(meeting.clone()).cast()) {
                return Err(SHARED_WORKER_IS_ELSEWHERE.into());
            }
            self.workers.push((WorkerId::Shared(id), meeting));
        }
        Ok(())
    }

    /// Has all of them write themselves, each on its own thread.
    fn write(&self) -> WrittenWorkers {
        for (_, meeting) in &self.workers {
            meeting.set(Progress::IsToBeWritten);
        }
        let mut written = Vec::with_capacity(self.workers.len());
        for (id, meeting) in &self.workers {
            let progress = meeting.wait_while(None, |progress| matches!(progress, Progress::IsToBeWritten));
            if let Some(mut progress) = progress
                && let Progress::Written(result) = &mut *progress
            {
                written.push((*id, core::mem::replace(result, Err(WhyNotWritten::default()))));
            }
        }
        written
    }
}

type WrittenWorkers = Vec<(WorkerId, Result<SavedAgent, WhyNotWritten>)>;

/// Why an agent was not written.
#[derive(Default)]
pub(super) struct WhyNotWritten {
    pub(super) refusals: Vec<Refusal>,
    /// The lines of describe_what_holds_the_refused_cells().
    pub(super) holders: String,
}

impl<T: Into<Obstacle>> From<T> for WhyNotWritten {
    fn from(obstacle: T) -> Self {
        Self {
            refusals: vec![Refusal::new(obstacle)],
            holders: String::new(),
        }
    }
}

/// What the agent of this thread keeps while it is written.
struct Saving {
    channels: Arc<WrittenChannels>,
    /// Whether another agent of the page sent this one something that is not in the queue of a port: an exception that a
    /// worker reports, or a message of a BroadcastChannel, which goes by way of the browser process.
    is_something_on_its_way: bool,
    /// Why they do not rest, if they do not. A record takes the one that it is about.
    workers: Result<WrittenWorkers, Obstacle>,
    /// The ids of the shared workers that are in the file, by their numbers.
    shared_workers: Vec<u64>,
    ports: Vec<WrittenPort>,
}

impl Saving {
    fn new(
        channels: Arc<WrittenChannels>,
        is_something_on_its_way: bool,
        workers: Result<WrittenWorkers, Obstacle>,
    ) -> Self {
        Self {
            channels,
            is_something_on_its_way,
            workers,
            shared_workers: Vec::new(),
            ports: Vec::new(),
        }
    }
}

/// A port that is in the file and has a channel to another agent.
struct WrittenPort {
    number_of_channel: u64,
    address: usize,
    count_of_messages: usize,
}

/// An agent that is in a file and stands still, until it goes on or goes away.
struct WrittenAgent {
    channels: Arc<WrittenChannels>,
    workers: RestingWorkers,
    ports: Vec<WrittenPort>,
    ports_without_channel: Vec<(u64, CellRoot<EmbedderCell<Wrapped<MessagePort>>>)>,
}

impl WrittenAgent {
    fn new(channels: Arc<WrittenChannels>, workers: RestingWorkers, ports: Vec<WrittenPort>) -> Self {
        Self {
            channels,
            workers,
            ports,
            ports_without_channel: Vec::new(),
        }
    }

    /// Hands over the ends of the channels that lead out of the page, and has the workers do the same.
    fn hand_ports_over(&mut self, vm: &Vm) {
        for written in self.ports.drain(..) {
            let number = written.number_of_channel;
            if !self.channels.leads_out(number) {
                continue;
            }
            let port = MessagePort::at_address(written.address).expect("a port of an agent that stands still stays");
            self.ports_without_channel.push((number, CellRoot::new(port)));
            let end = MessagePort::hand_over(port, vm, written.count_of_messages);
            lock(&self.channels.channels)[number as usize].is_handed_over = true;
            lock(&self.channels.ends_that_lead_out).insert(number, end);
        }
        self.workers.hand_ports_over();
    }

    fn go_on(mut self, vm: &Vm) {
        for (number, port) in self.ports_without_channel.drain(..) {
            let end = lock(&self.channels.ends_that_lead_out).remove(&number);
            if let Some(end) = end
                && let Err(error) = MessagePort::take_back(port.cell(), vm, end)
            {
                ak::warnln!("Failed to decode a MessagePort message: {error:?}");
            }
        }
    }

    fn end(self) {
        self.workers.end();
    }
}

/// What the agent of this thread keeps while it is loaded.
struct Loading {
    channels: Arc<LoadedChannels>,
    /// Workers whose records are read, by the addresses of their outside ports.
    to_start: Vec<(usize, SavedRunningWorker)>,
    /// The numbers of the workers of each SharedWorker, in the same way.
    shared_to_start: Vec<(usize, u64)>,
    shared_workers: HashMap<u64, SharedWorkerToStart>,
    /// Shared workers that went on without the page, in the same way.
    shared_to_join: Vec<(usize, SavedWorkerOutsideOfPage)>,
    started: Vec<Arc<Meeting>>,
    /// What runs the shared workers for this page, of which others may be owners by now.
    agents_of_shared_workers: Vec<ForeignCellRoot>,
}

struct SharedWorkerToStart {
    saved: SavedRunningWorker,
    /// Its id, once the first SharedWorker started it.
    id: Option<u64>,
}

thread_local! {
    static SAVING: RefCell<Option<Saving>> = const { RefCell::new(None) };
    static LOADING: RefCell<Option<Loading>> = const { RefCell::new(None) };
    static WRITTEN_PAGE: RefCell<Option<WrittenAgent>> = const { RefCell::new(None) };
    static BROADCAST_CHANNELS_OF_WORKERS: RefCell<Vec<OpenBroadcastChannel>> = const { RefCell::new(Vec::new()) };
}

/// What the workers of this agent had open when it was last written, and theirs.
pub(super) fn broadcast_channels_of_workers() -> Vec<OpenBroadcastChannel> {
    BROADCAST_CHANNELS_OF_WORKERS.with_borrow(Clone::clone)
}

fn broadcast_channels_of_this_agent() -> Vec<OpenBroadcastChannel> {
    open_channels_of_agent()
        .into_iter()
        .map(|(storage_key, name)| (storage_key.origin.serialize(), name.to_utf16().into_owned()))
        .collect()
}

/// Writes the agent of a page while all of its workers rest. They go on afterwards, unless the page is written and stays
/// frozen: then they rest until let_page_go_on() or end_page().
///
/// `ask_browser_process` has to wait for an answer: what this agent sent before is there then for the workers, which ask as
/// well before they write themselves.
pub(super) fn while_workers_rest<T, A, E>(
    vm: &Vm,
    realm: Gc<Realm>,
    stays_frozen: bool,
    ask_browser_process: impl FnOnce() -> Result<A, E>,
    write: impl FnOnce(A) -> Result<T, E>,
) -> Result<T, E> {
    let channels = WrittenChannels::new(stays_frozen);
    let resting = RestingWorkers::call(vm, realm, &channels);
    let has_resting_workers = resting.as_ref().is_ok_and(|resting| !resting.workers.is_empty());
    // NB: This is before the question to the browser process, which can leave an event of its own.
    let is_something_on_its_way = has_resting_workers && is_event_waiting();
    let answer = ask_browser_process()?;
    let workers = resting.as_ref().map(RestingWorkers::write).map_err(Clone::clone);
    SAVING.set(Some(Saving::new(channels.clone(), is_something_on_its_way, workers)));
    let result = write(answer);
    let ports = SAVING.take().map_or_else(Vec::new, |saving| saving.ports);
    BROADCAST_CHANNELS_OF_WORKERS.set(core::mem::take(&mut *lock(&channels.broadcast_channels_of_workers)));
    if stays_frozen
        && result.is_ok()
        && let Ok(resting) = resting
    {
        WRITTEN_PAGE.set(Some(WrittenAgent::new(channels, resting, ports)));
    }
    result
}

/// Takes the ends of the channels that lead out of the page that while_workers_rest() left frozen, by the numbers that they
/// have in the file.
pub(super) fn hand_ports_of_page_over(vm: &Vm) -> HashMap<u64, HandedOverPort> {
    WRITTEN_PAGE.with_borrow_mut(|page| {
        let Some(page) = page else {
            return HashMap::new();
        };
        page.hand_ports_over(vm);
        core::mem::take(&mut *lock(&page.channels.ends_that_lead_out))
    })
}

/// Has the workers of the page that while_workers_rest() left frozen go on, and the page have its ends of channels again.
/// Returns false, and does nothing, if some of those are missing.
pub(super) fn let_page_go_on(vm: &Vm, ends_that_lead_out: HashMap<u64, HandedOverPort>) -> bool {
    let Some(page) = WRITTEN_PAGE.take() else {
        return true;
    };
    let count_of_missing_ends = lock(&page.channels.channels)
        .iter()
        .filter(|channel| channel.is_handed_over)
        .count();
    if ends_that_lead_out.len() != count_of_missing_ends {
        WRITTEN_PAGE.set(Some(page));
        return false;
    }
    *lock(&page.channels.ends_that_lead_out) = ends_that_lead_out;
    page.go_on(vm);
    true
}

/// Has the workers of the page that while_workers_rest() left frozen end with it.
pub(super) fn end_page() {
    if let Some(page) = WRITTEN_PAGE.take() {
        page.end();
    }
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
    let (is_something_on_its_way, why_they_do_not_rest) = SAVING.with_borrow(|saving| {
        saving.as_ref().map_or((false, None), |saving| {
            (saving.is_something_on_its_way, saving.workers.as_ref().err().cloned())
        })
    });
    if let Some(why) = why_they_do_not_rest {
        writer.refuse(why);
    }
    if is_something_on_its_way {
        writer.refuse_for_now(SOMETHING_IS_ON_ITS_WAY);
    }
}

/// Does what check_workers() does, and refuses the page if a channel leads out of it and may not.
pub(super) fn check_page(writer: &mut Writer<'_>) {
    check_workers(writer);
    let leads_out = SAVING.with_borrow(|saving| {
        saving.as_ref().is_some_and(|saving| {
            saving.workers.is_ok() && !saving.channels.may_lead_out && saving.channels.one_leads_out()
        })
    });
    if leads_out {
        writer.refuse("MessagePort: its other end is not in the page");
    }
}

/// The number of the channel that the end is one of, while a page is written with the port that has the end, and with this
/// many messages of the port.
pub(crate) fn number_of_channel(end: &PortChannelEnd, address_of_port: usize, count_of_messages: usize) -> Option<u64> {
    let (address, side) = end.address_of_channel_and_side();
    number_of_end(Some(address), side, address_of_port, count_of_messages)
}

/// The same for a port whose other end is not in this process, and none of whose messages are in the file. None if no
/// channel may lead out of the page.
pub(crate) fn number_of_outside_port(address_of_port: usize) -> Option<u64> {
    let may_lead_out = SAVING.with_borrow(|saving| saving.as_ref().is_some_and(|saving| saving.channels.may_lead_out));
    may_lead_out.then(|| number_of_end(None, 0, address_of_port, 0))?
}

fn number_of_end(
    address_of_channel: Option<usize>,
    side: usize,
    address_of_port: usize,
    count_of_messages: usize,
) -> Option<u64> {
    SAVING.with_borrow_mut(|saving| {
        let saving = saving.as_mut()?;
        let mut channels = lock(&saving.channels.channels);
        let known = address_of_channel.and_then(|address| {
            let mut channels = channels.iter();
            channels.position(|channel| channel.address == Some(address))
        });
        let number = known.unwrap_or_else(|| {
            channels.push(WrittenChannel {
                address: address_of_channel,
                is_end_written: [false; 2],
                is_handed_over: false,
            });
            channels.len() - 1
        });
        channels[number].is_end_written[side] = true;
        saving.ports.push(WrittenPort {
            number_of_channel: number as u64,
            address: address_of_port,
            count_of_messages,
        });
        Some(number as u64)
    })
}

/// An end of the channel with the number, while a page is loaded. There are two, or one that leads out of the page.
pub(crate) fn take_end_of_channel(number: u64) -> Result<PortChannelEnd, Refusal> {
    use std::collections::hash_map::Entry;
    LOADING.with_borrow(|loading| {
        let channels = &loading
            .as_ref()
            .expect("a port is read while a page is loaded")
            .channels;
        if let Some(end) = lock(&channels.ends_that_lead_out).remove(&number) {
            lock(&channels.inside).insert(number, None);
            return end
                .into_end()
                .map_err(|error| Refusal::new(format!("MessagePort: a message that cannot be read: {error:?}")));
        }
        match lock(&channels.inside).entry(number) {
            Entry::Occupied(mut entry) => {
                let end = entry.get_mut().take();
                end.ok_or_else(|| Refusal::damaged("a channel has too many ends"))
            }
            Entry::Vacant(entry) => {
                let (end, other_end) = PortChannelEnd::create_pair();
                entry.insert(Some(other_end));
                Ok(end)
            }
        }
    })
}

/// Whether a Worker owns the event target.
pub(crate) fn is_event_target_of_worker(vm: &Vm, target: &EventTargetCell) -> bool {
    let owner = dom_snapshot::owner_of_event_target(on_main_thread(vm), target);
    // SAFETY: An event target keeps its owner alive.
    owner.is_some_and(|owner| interfaces::is_of_interface::<Worker>(unsafe { Gc::from_non_null(owner.cast()) }))
}

/// What the worker was started with.
fn describe_worker(agent: &CppCell) -> SavedWorkerOutsideOfPage {
    unsafe extern "C" fn on_worker(
        context: *mut c_void,
        url: &RustUrl,
        name: LentUtf16String<'_>,
        r#type: WorkerType,
        credentials: RequestCredentials,
        extended_lifetime: bool,
    ) {
        // SAFETY: The context is the Option below, and LibWeb lends a valid URL.
        unsafe {
            let url = url.to_url().serialize(ExcludeFragment::No).as_bytes().to_vec();
            *context.cast::<Option<SavedWorkerOutsideOfPage>>() = Some(SavedWorkerOutsideOfPage {
                constructor_url: SavedBytes(url),
                r#type,
                credentials,
                name: name.to_utf16_string(),
                extended_lifetime,
            });
        }
    }
    let mut described = None;
    // SAFETY: The agent is live, and the description outlives the call.
    unsafe { web_page_snapshot_describe_worker(agent.as_ptr(), (&raw mut described).cast(), on_worker) };
    described.expect("LibWeb describes the worker")
}

/// Takes the state that the worker wrote, for the record that has it. None if the page is refused.
fn take_written_worker(writer: &mut Writer<'_>, id: WorkerId, agent: &CppCell) -> Option<SavedRunningWorker> {
    let written = SAVING.with_borrow_mut(|saving| {
        let workers = saving.as_mut()?.workers.as_mut().ok()?;
        let index = workers.iter().position(|(other, _)| *other == id);
        Some(index.map(|index| workers.swap_remove(index).1))
    });
    let agent_state = match written {
        // NB: check_page() refuses the page then.
        None => return None,
        Some(None) => {
            writer.refuse("a worker that did not rest");
            return None;
        }
        Some(Some(Err(WhyNotWritten { refusals, holders }))) => {
            for refusal in refusals {
                writer.refuse(Obstacle {
                    what: format!("in a worker: {refusal}").into(),
                    passes: refusal.passes,
                });
            }
            leftovers::note_holders_in_worker(&holders);
            return None;
        }
        Some(Some(Ok(state))) => state,
    };
    let described = describe_worker(agent);
    Some(SavedRunningWorker {
        constructor_url: described.constructor_url,
        r#type: described.r#type,
        credentials: described.credentials,
        name: described.name,
        agent: agent_state,
    })
}

/// The worker that the agent runs, or None if it has ended.
pub(crate) fn saved_running_worker(writer: &mut Writer<'_>, agent: &CppCell) -> Option<SavedRunningWorker> {
    // SAFETY: The agent is live.
    let token = unsafe { web_page_snapshot_token_of_worker(agent.as_ptr()) };
    if token == 0 || writer.is_searching() {
        return None;
    }
    take_written_worker(writer, WorkerId::Dedicated(token), agent)
}

/// The same for the agent of a SharedWorker.
pub(crate) fn saved_shared_worker(writer: &mut Writer<'_>, agent: &CppCell) -> Option<SavedSharedWorkerOfPage> {
    let id = id_of_shared_worker(agent)?;
    if writer.is_searching() {
        return None;
    }
    let (number, is_first) = SAVING.with_borrow_mut(|saving| {
        let shared_workers = &mut saving.as_mut()?.shared_workers;
        let known = shared_workers.iter().position(|other| *other == id);
        Some(known.map_or_else(
            || {
                shared_workers.push(id);
                (shared_workers.len() - 1, true)
            },
            |number| (number, false),
        ))
    })?;
    let goes_on_without_page =
        SAVING.with_borrow(|saving| saving.as_ref().is_some_and(|saving| saving.channels.may_lead_out));
    Some(SavedSharedWorkerOfPage {
        number: number as u64,
        worker: match is_first && !goes_on_without_page {
            true => Some(take_written_worker(writer, WorkerId::Shared(id), agent)?),
            false => None,
        },
        outside_worker: goes_on_without_page.then(|| describe_worker(agent)),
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
            false,
            SharedWorkerOfSavedPage::No,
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

/// Keeps what start_shared() needs, for each SharedWorker of the page.
pub(crate) fn start_shared_later(port: Ref<MessagePort>, worker: SavedSharedWorkerOfPage) -> Result<(), Refusal> {
    LOADING.with_borrow_mut(|loading| {
        let loading = loading.as_mut().expect("a SharedWorker is read while a page is loaded");
        if let Some(outside_worker) = worker.outside_worker {
            loading.shared_to_join.push((port.as_ptr().addr(), outside_worker));
            return Ok(());
        }
        loading.shared_to_start.push((port.as_ptr().addr(), worker.number));
        if let Some(saved) = worker.worker {
            let worker_to_start = SharedWorkerToStart { saved, id: None };
            if loading.shared_workers.insert(worker.number, worker_to_start).is_some() {
                return Err(Refusal::damaged("a shared worker has two states"));
            }
        }
        Ok(())
    })
}

/// Joins the shared worker that went on without the page and that start_shared_later() keeps for the SharedWorker, if there
/// is one, and returns the WorkerAgentParent that stands for it.
fn join_shared(
    loader: &mut Loader<'_>,
    worker: &EventTargetCell,
    port: Ref<MessagePort>,
) -> Result<Option<CppCell>, Refusal> {
    let to_join = LOADING.with_borrow_mut(|loading| {
        let workers = &mut loading.as_mut()?.shared_to_join;
        let index = workers.iter().position(|(other, _)| *other == port.as_ptr().addr())?;
        Some(workers.swap_remove(index).1)
    });
    let Some(to_join) = to_join else {
        return Ok(None);
    };
    let url = parse_url(&to_join.constructor_url)?;
    // SAFETY: As in start(). Null stands for no meeting.
    let agent = unsafe {
        CppCell::from_raw(web_page_snapshot_run_worker(
            core::ptr::from_ref(worker).cast_mut().cast(),
            &RustUrl::from_url(&url),
            settings_object_of_realm(loader.vm(), loader.realm()).as_ptr(),
            cell_into_abi(port),
            to_join.name,
            to_join.r#type,
            to_join.credentials,
            to_join.extended_lifetime,
            SharedWorkerOfSavedPage::WentOnWithoutPage,
            core::ptr::null(),
        ))
    };
    if id_of_shared_worker(&agent).is_none() {
        // NB: The SharedWorker gets an error event, as for a worker that ends while the page runs.
        if goes_on_without_what_is_gone() {
            return Ok(None);
        }
        return Err(Refusal::new(
            "a shared worker that did not go on until the page came back",
        ));
    }
    LOADING.with_borrow_mut(|loading| {
        if let Some(loading) = loading {
            loading.agents_of_shared_workers.push(root_of(&agent));
        }
    });
    Ok(Some(agent))
}

/// Starts the shared worker that start_shared_later() keeps for the SharedWorker, if there is one, or joins it if another
/// SharedWorker started it or it went on without the page, and returns the WorkerAgentParent that runs it.
pub(crate) fn start_shared(
    loader: &mut Loader<'_>,
    worker: &EventTargetCell,
    port: Ref<MessagePort>,
) -> Result<Option<CppCell>, Refusal> {
    if let Some(agent) = join_shared(loader, worker, port)? {
        return Ok(Some(agent));
    }
    let started = LOADING.with_borrow_mut(|loading| {
        let loading = loading
            .as_mut()
            .expect("a SharedWorker is loaded while a page is loaded");
        let ports = &mut loading.shared_to_start;
        let index = ports.iter().position(|(other, _)| *other == port.as_ptr().addr())?;
        let number = ports.swap_remove(index).1;
        Some((number, loading.shared_workers.remove(&number), loading.channels.clone()))
    });
    let Some((number, to_start, channels)) = started else {
        return Ok(None);
    };
    let mut to_start = to_start.ok_or_else(|| Refusal::damaged("a shared worker has no state"))?;
    let url = parse_url(&to_start.saved.constructor_url)?;
    parse_url(&to_start.saved.agent.url)?;
    let meeting = to_start.id.is_none().then(|| {
        let state = Arc::new(to_start.saved.agent.clone());
        Meeting::new(Purpose::ToLoad(channels, state))
    });
    // SAFETY: As in start(). Null stands for no meeting.
    let agent = unsafe {
        CppCell::from_raw(web_page_snapshot_run_worker(
            core::ptr::from_ref(worker).cast_mut().cast(),
            &RustUrl::from_url(&url),
            settings_object_of_realm(loader.vm(), loader.realm()).as_ptr(),
            cell_into_abi(port),
            to_start.saved.name.clone(),
            to_start.saved.r#type,
            to_start.saved.credentials,
            false,
            match &meeting {
                Some(_) => SharedWorkerOfSavedPage::BringsState,
                None => SharedWorkerOfSavedPage::JoinsOtherOfPage,
            },
            meeting
                .clone()
                .map_or(core::ptr::null(), |meeting| Arc::into_raw(meeting).cast()),
        ))
    };
    let id = id_of_shared_worker(&agent).filter(|id| to_start.id.is_none_or(|started| started == *id));
    let Some(id) = id else {
        if !goes_on_without_what_is_gone() {
            return Err(Refusal::new(
                "a shared worker that cannot go on, as one like it runs already",
            ));
        }
        LOADING.with_borrow_mut(|loading| {
            if let Some(loading) = loading {
                loading.shared_workers.insert(number, to_start);
            }
        });
        return Ok(None);
    };
    to_start.id = Some(id);
    LOADING.with_borrow_mut(|loading| {
        let loading = loading
            .as_mut()
            .expect("a SharedWorker is loaded while a page is loaded");
        loading.shared_workers.insert(number, to_start);
        loading.agents_of_shared_workers.push(root_of(&agent));
        loading.started.extend(meeting);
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

fn root_of(agent: &CppCell) -> ForeignCellRoot {
    let agent = NonNull::new(agent.as_ptr()).expect("a CppCell holds a cell");
    // SAFETY: The CppCell keeps the cell alive.
    unsafe { ForeignCellRoot::new(agent) }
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
        shared_to_start: Vec::new(),
        shared_workers: HashMap::new(),
        shared_to_join: Vec::new(),
        started: Vec::new(),
        agents_of_shared_workers: Vec::new(),
    }));
    let loaded = load();
    let (started, agents_of_shared_workers) = LOADING.take().map_or_else(Default::default, |loading| {
        (loading.started, loading.agents_of_shared_workers)
    });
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
        // NB: The page is loaded from the network next, and its SharedWorker objects must not find these workers.
        for agent in agents_of_shared_workers {
            // SAFETY: The agent is live.
            unsafe { web_html_terminate_worker_agent(agent.cell().as_ptr()) };
        }
        return None;
    }
    for meeting in started {
        meeting.set(Progress::IsOver { goes_on: true });
    }
    agent
}

/// Whether the page that is loaded, of which this agent is, rather finds its databases and shared workers closed than is
/// refused, if they are gone.
pub(crate) fn goes_on_without_what_is_gone() -> bool {
    LOADING.with_borrow(|loading| {
        loading
            .as_ref()
            .is_some_and(|loading| loading.channels.goes_on_without_what_is_gone)
    })
}

/// Loads the agent of a page, and its workers.
pub(super) fn load_page_with_workers<T>(
    outside: OutsideOfPage,
    load: impl FnOnce() -> Result<T, Vec<Refusal>>,
    on_loaded: impl FnOnce(),
) -> Result<T, Vec<Refusal>> {
    let channels = LoadedChannels::new(outside);
    let mut result = Ok(());
    let agent = while_workers_load(channels.clone(), load, |loaded| {
        result = loaded.and_then(|()| channels.check_ends()).map(|()| on_loaded());
        result.is_ok()
    });
    result.map(|()| agent.expect("the workers go on"))
}

// What a worker does, on its own thread.

fn write_worker(vm: &Vm, global_scope: WorkerGlobalScopeRef) -> Result<SavedAgent, WhyNotWritten> {
    snapshot::set_embedder(&EMBEDDER);
    leftovers::forget_the_refused_cells();
    let settings_object = global_scope.relevant_settings_object();
    let realm = settings_object.realm();
    let Some((status, headers)) = global_scope.response_for_snapshot() else {
        return Err("the response of the script is not known".into());
    };
    if let Some(what) = snapshot::what_keeps_agent_from_a_snapshot(vm) {
        return Err(WhyNotWritten {
            refusals: vec![what],
            ..Default::default()
        });
    }
    let world = super::world_to_compare_with(vm, None);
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
                    other_world: None,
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
        file: SavedBytes(file.map_err(|refusals| WhyNotWritten {
            refusals,
            holders: leftovers::describe_what_holds_the_refused_cells(),
        })?),
    })
}

/// Writes a shared worker whose owners are all away, on its own thread, and has it stand still if that succeeds, as
/// while_workers_rest() does with a page.
pub(super) fn write_shared_worker(
    vm: &Vm,
    global_scope: WorkerGlobalScopeRef,
) -> Result<SharedWorkerFile, WhyNotWritten> {
    if global_scope.is_closing() {
        return Err(Obstacle::that_passes(WORKER_IS_BUSY).into());
    }
    let realm = global_scope.relevant_settings_object().realm();
    let ask_browser_process = || match has_unhandled_messages_of_browser_process(realm) {
        true => Err(Obstacle::that_passes(SOMETHING_IS_ON_ITS_WAY).into()),
        false => Ok(()),
    };
    let agent = while_workers_rest(vm, realm, true, ask_browser_process, |()| {
        match active_service_worker_of(realm) {
            // NB: It could have a message for the worker.
            Some(_) => Err("a shared worker that a service worker controls".into()),
            None => write_worker(vm, global_scope),
        }
    })?;
    Ok(SharedWorkerFile {
        url: agent.url.0,
        status: agent.status,
        headers: agent
            .headers
            .into_iter()
            .map(|(name, value)| (name.0, value.0))
            .collect(),
        time_origin: agent.time_origin,
        body: agent.file.0,
    })
}

/// A shared worker that has a file of its own.
pub(super) struct SharedWorkerFile {
    pub(super) url: Vec<u8>,
    pub(super) status: u16,
    pub(super) headers: Vec<(Vec<u8>, Vec<u8>)>,
    /// In milliseconds since the Unix epoch.
    pub(super) time_origin: f64,
    pub(super) body: Vec<u8>,
}

/// The meeting for the thread of a shared worker that goes on from its own file. If a page of this thread is loaded, that
/// waits for the worker, and otherwise the worker goes on by itself.
pub(super) fn meeting_with_shared_worker(file: SharedWorkerFile, numbers_of_outside_ports: &[u64]) -> *const c_void {
    let headers = file.headers.into_iter();
    let agent = SavedAgent {
        url: SavedBytes(file.url),
        status: file.status,
        headers: headers
            .map(|(name, value)| (SavedBytes(name), SavedBytes(value)))
            .collect(),
        time_origin: file.time_origin,
        has_own_controller: false,
        file: SavedBytes(file.body),
    };
    let channels = LoadedChannels::with_stand_ins(numbers_of_outside_ports);
    let purpose = Purpose::ToLoad(channels, Arc::new(agent));
    let meeting = LOADING.with_borrow_mut(|loading| {
        let meeting = Meeting::of_worker(purpose, true, loading.is_none());
        if let Some(loading) = loading {
            loading.started.push(meeting.clone());
        }
        meeting
    });
    Arc::into_raw(meeting).cast()
}

/// Gives a shared worker with a file of its own, which is loaded, its ports with everything that came for them. Returns
/// false if the worker can't go on with them.
///
/// # Safety
///
/// `meeting` must be a share of a live meeting.
pub(super) unsafe fn give_outside_ports(meeting: *const c_void, outside_ports: HashMap<u64, HandedOverPort>) -> bool {
    // SAFETY: Guaranteed by the caller.
    let Purpose::ToLoad(channels, _) = &(unsafe { meeting_of(meeting) }).purpose else {
        return false;
    };
    let given = channels.replace_stand_ins(outside_ports);
    if let Err(error) = &given {
        ak::warnln!("A shared worker is not loaded: a message that cannot be read: {error:?}");
    }
    given.is_ok()
}

/// Rests until the owner of the worker goes on, and writes the worker if the owner says so. Returns false if the worker is
/// to end with its owner instead of going on.
///
/// # Safety
///
/// `meeting` must be a share of a live meeting, and `global_scope` a live WorkerGlobalScope of this thread. Nothing further
/// up the stack may hold a cell that is not rooted.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn web_page_snapshot_rest(meeting: *const c_void, global_scope: *mut c_void) -> bool {
    // SAFETY: Guaranteed by the caller.
    let (meeting, global_scope) = unsafe { (meeting_of(meeting), WorkerGlobalScope::of(global_scope)) };
    let Purpose::ToSave(channels) = &meeting.purpose else {
        return true;
    };
    let vm = Vm::of_this_thread();
    let realm = global_scope.relevant_settings_object().realm();
    let resting = match global_scope.is_closing() {
        true => Err(Obstacle::that_passes(WORKER_IS_BUSY)),
        false => RestingWorkers::call(vm, realm, channels),
    };
    let Ok(resting) = resting else {
        meeting.set(Progress::IsBusy);
        return true;
    };
    // NB: This is before the question to the browser process, which can leave an event of its own.
    let is_event_waiting = is_event_waiting();
    has_unhandled_messages_of_browser_process(realm);
    meeting.set(Progress::Rests);
    let progress = meeting.wait_while(None, |progress| matches!(progress, Progress::Rests));
    let is_to_be_written = matches!(progress.as_deref(), Some(Progress::IsToBeWritten));
    drop(progress);
    if !is_to_be_written {
        return true;
    }
    // NB: All agents of the page rest by now, so what they sent is here.
    let is_something_on_its_way = is_event_waiting || has_unhandled_messages_of_browser_process(realm);
    SAVING.set(Some(Saving::new(
        channels.clone(),
        is_something_on_its_way,
        Ok(resting.write()),
    )));
    let written = write_worker(vm, global_scope);
    lock(&channels.broadcast_channels_of_workers).extend(broadcast_channels_of_this_agent());
    let ports = SAVING.take().map_or_else(Vec::new, |saving| saving.ports);
    let mut worker = WrittenAgent::new(channels.clone(), resting, ports);
    meeting.set(Progress::Written(written));
    loop {
        let progress = meeting.wait_while(None, |progress| {
            matches!(progress, Progress::Written(_) | Progress::HasHandedPortsOver)
        });
        let goes_on = match progress.as_deref() {
            Some(Progress::IsToHandPortsOver) => None,
            Some(Progress::IsOver { goes_on }) => Some(*goes_on),
            _ => unreachable!("a worker that is written waits for the end of the meeting"),
        };
        drop(progress);
        match goes_on {
            None => {
                worker.hand_ports_over(vm);
                meeting.set(Progress::HasHandedPortsOver);
            }
            Some(true) => {
                worker.go_on(vm);
                return true;
            }
            Some(false) => {
                worker.end();
                return false;
            }
        }
    }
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
/// something of the page is refused. One with a file of its own then asks the browser process for its ports, which it gets
/// by web_page_snapshot_give_ports_to_worker(). Returns false if such a worker is refused, or is not to go on.
///
/// # Safety
///
/// `share_of_meeting` must be a share of a live meeting for loading, `global_scope` a live WorkerGlobalScope of this thread,
/// and `ask_for_outside_ports` safe to call with `context`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn web_page_snapshot_load_worker(
    share_of_meeting: *const c_void,
    global_scope: *mut c_void,
    context: *mut c_void,
    ask_for_outside_ports: unsafe extern "C" fn(context: *mut c_void, meeting: *const c_void) -> bool,
) -> bool {
    // SAFETY: Guaranteed by the caller.
    let (meeting, global_scope) = unsafe { (meeting_of(share_of_meeting), WorkerGlobalScope::of(global_scope)) };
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
                let loaded = loaded.and_then(|()| match meeting.has_own_file {
                    true => channels.check_ends(),
                    false => Ok(()),
                });
                let goes_on = if meeting.is_without_owner {
                    if let Err(refusals) = &loaded {
                        ak::warnln!("A shared worker is not loaded: {}", super::list_of(refusals));
                    }
                    loaded.is_ok()
                } else {
                    meeting.set(Progress::Loaded(loaded.map_err(|refusals| super::list_of(&refusals))));
                    meeting.wait_until_over()
                };
                // SAFETY: Guaranteed by the caller.
                goes_on && (!meeting.has_own_file || unsafe { ask_for_outside_ports(context, share_of_meeting) })
            },
        );
        super::run_steps_once_loaded(vm, realm, state.ok_or(())?);
        Ok::<_, ()>(())
    });
    loaded.is_ok()
}

#[unsafe(no_mangle)]
pub extern "C" fn web_page_snapshot_stand_still() -> ! {
    loop {
        std::thread::park();
    }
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

fn is_shared_worker(realm: Gc<Realm>) -> bool {
    let global_scope = wrappable_of(&realm.global_object()).expect("the global object of a worker wraps it");
    // SAFETY: The realm keeps the global scope alive, which is the start of a cell.
    super::name_of_cell(unsafe { Gc::from_non_null(global_scope.cast()) }) == "SharedWorkerGlobalScope"
}

/// The parts of a window that a worker has as well.
const PARTS_AS_OF_WINDOWS: &[&str] = &[
    "event targets of the window",
    "fetch() calls whose connection is lost",
    "locks",
    "module map",
    "navigator.languages",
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
    "is popup",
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
const PARTS_THAT_ARE_EMPTY_IN_WORKERS: &[&str] = &[
    "blob URL store",
    "copies of values of other worlds",
    "promises that mirror those of other worlds",
];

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

const fn is_as_of_windows(name: &str) -> bool {
    let mut index = 0;
    while index < PARTS_AS_OF_WINDOWS.len() {
        if ak::const_str_eq(PARTS_AS_OF_WINDOWS[index], name) {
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
        wire: Option::<Ref<MessagePort>>::wire,
        write: |writer, _| global_scope_of(writer.realm()).inside_port().write(writer),
        read: |loader, wire| {
            let port = Option::<Ref<MessagePort>>::read(loader, wire)?;
            if port.is_none() != is_shared_worker(loader.realm()) {
                return Err(Refusal::damaged("only a dedicated worker has an inside port"));
            }
            if let Some(port) = port {
                global_scope_of(loader.realm()).set_internal_port(port);
            }
            Ok(())
        },
    },
];
