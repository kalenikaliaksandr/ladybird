/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

use crate::backend::Backend;
use crate::capture_activity::CaptureActivity;
use crate::capture_devices::CaptureDevices;
use crate::control_connection::BrowserConnection;
use crate::ipc_types::audio_server_control_client::messages as browser_messages;
use crate::null_backend::open_null_output_stream;
use crate::playback_stream_mixer::{
    AUDIBILITY_SMOOTHING, MixerConfiguration, PlaybackGroupAuthorization, PlaybackGroupMuteState, PlaybackStreamMixer,
    SILENCE_BEFORE_RELEASING_DEVICE, SilentStreamFactory,
};
use crate::server_connection::{CaptureDecision, ServerConnection, ServerConnectionOwner};
use libaudio_rust::audio_devices::AudioDevices;
use libaudio_rust::null_playback_stream::NULL_OUTPUT_SAMPLE_SPECIFICATION;
use libaudio_rust::playback_group_id::PlaybackGroupId;
use libcore_rust::event_loop_handle::EventLoopHandle;
use libipc_rust::transport::Transport;
use libipc_rust::wire::{ByteString, EndpointMessage};
use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::rc::{Rc, Weak};
use std::sync::Arc;

// The device never underruns, since the mix is silence where no client has frames, so its own buffer can stay well
// below the lookahead the clients keep in their rings.
const DEVICE_TARGET_LATENCY_MS: u32 = 40;

struct Tab {
    mixer: Rc<PlaybackStreamMixer>,
    connections: HashMap<u64, Rc<ServerConnection>>,
}

type GroupsByTab = RefCell<HashMap<u64, HashSet<PlaybackGroupId>>>;

// The tabs with connected client processes: each has a mixer, and the Browser's word on whether its pages hold the
// microphone permission, on which playback groups may play, and on which the user has muted. What the Browser says holds
// for the tab's clients, present and future, since a client can reconnect while the Browser's word stands.
pub(crate) struct Tabs {
    weak_self: Weak<Tabs>,
    event_loop: EventLoopHandle,
    browser: Arc<BrowserConnection>,
    backend: Rc<dyn Backend>,
    audio_devices: Rc<AudioDevices>,
    capture_devices: Rc<CaptureDevices>,
    capture_activity: CaptureActivity,

    tabs: RefCell<HashMap<u64, Tab>>,
    next_client_id: Cell<u64>,
    tabs_with_capture_permission: RefCell<HashSet<u64>>,
    authorized_playback_groups: GroupsByTab,
    muted_playback_groups: GroupsByTab,
}

impl Tabs {
    pub(crate) fn create(
        event_loop: EventLoopHandle,
        browser: Arc<BrowserConnection>,
        backend: Rc<dyn Backend>,
        audio_devices: Rc<AudioDevices>,
    ) -> Rc<Tabs> {
        Rc::new_cyclic(|weak_self: &Weak<Tabs>| Tabs {
            weak_self: weak_self.clone(),
            browser,
            capture_devices: CaptureDevices::create(event_loop.clone(), backend.clone(), audio_devices.clone()),
            event_loop,
            backend,
            audio_devices,
            capture_activity: CaptureActivity::default(),
            tabs: RefCell::new(HashMap::new()),
            next_client_id: Cell::new(1),
            tabs_with_capture_permission: RefCell::new(HashSet::new()),
            authorized_playback_groups: GroupsByTab::default(),
            muted_playback_groups: GroupsByTab::default(),
        })
    }

    fn post<Message>(&self, message: Message)
    where
        Message: EndpointMessage<Endpoint = crate::ipc_types::audio_server_control_client::Endpoint>,
    {
        let _ = self.browser.post(message);
    }

    fn create_mixer(&self, tab_id: u64) -> Rc<PlaybackStreamMixer> {
        // A device is only played while the tab is heard. An output that plays into nothing already has no need to be let
        // go of.
        let silent_stream_factory = self.backend.plays_on_a_device().then(|| -> SilentStreamFactory {
            Box::new(|sample_specification, callback| {
                open_null_output_stream(sample_specification, DEVICE_TARGET_LATENCY_MS, callback)
            })
        });
        let backend = self.backend.clone();
        let tabs_of_audibility = self.weak_self.clone();
        let tabs_of_loss = self.weak_self.clone();
        let mixer = PlaybackStreamMixer::create(
            self.event_loop.clone(),
            MixerConfiguration {
                device_target_latency_ms: DEVICE_TARGET_LATENCY_MS,
                device_stream_factory: Box::new(move |callback, completion| {
                    // A device that cannot be opened plays into nothing, so the clients' clocks run and the tab keeps
                    // working.
                    let callback_of_fallback = callback.clone();
                    backend.open_output_stream(
                        DEVICE_TARGET_LATENCY_MS,
                        callback,
                        Box::new(move |stream| {
                            completion(stream.unwrap_or_else(|error| {
                                ak::warnln!("Failed to open the audio output: {error}; playing into nothing");
                                open_null_output_stream(
                                    NULL_OUTPUT_SAMPLE_SPECIFICATION,
                                    DEVICE_TARGET_LATENCY_MS,
                                    callback_of_fallback,
                                )
                            }));
                        }),
                    );
                }),
                silent_stream_factory,
                audibility_smoothing: AUDIBILITY_SMOOTHING,
                silence_before_releasing_device: SILENCE_BEFORE_RELEASING_DEVICE,
                on_group_audibility_changed: Box::new(move |group, audibility| {
                    if let Some(tabs) = tabs_of_audibility.upgrade() {
                        tabs.post(browser_messages::PlaybackGroupAudibilityChanged {
                            tab_id,
                            group,
                            audibility,
                        });
                    }
                }),
                on_device_lost: Box::new(move || {
                    if let Some(tabs) = tabs_of_loss.upgrade() {
                        for connection in tabs.connections_of(tab_id) {
                            connection.device_lost();
                        }
                    }
                }),
            },
        );
        for group in groups_of(&self.authorized_playback_groups, tab_id) {
            mixer.set_group_authorization(group, PlaybackGroupAuthorization::Authorized);
        }
        for group in groups_of(&self.muted_playback_groups, tab_id) {
            mixer.set_group_mute_state(group, PlaybackGroupMuteState::Muted);
        }
        mixer
    }

    fn mixer_of(&self, tab_id: u64) -> Option<Rc<PlaybackStreamMixer>> {
        self.tabs.borrow().get(&tab_id).map(|tab| tab.mixer.clone())
    }

    fn connections_of(&self, tab_id: u64) -> Vec<Rc<ServerConnection>> {
        let tabs = self.tabs.borrow();
        let Some(tab) = tabs.get(&tab_id) else {
            return Vec::new();
        };
        tab.connections.values().cloned().collect()
    }

    pub(crate) fn connect_client(&self, tab_id: u64, transport: Transport) {
        let mixer = self.mixer_of(tab_id).unwrap_or_else(|| {
            let mixer = self.create_mixer(tab_id);
            self.tabs.borrow_mut().insert(
                tab_id,
                Tab {
                    mixer: mixer.clone(),
                    connections: HashMap::new(),
                },
            );
            mixer
        });
        let client_id = self.next_client_id.get();
        self.next_client_id.set(client_id.wrapping_add(1));
        let connection = ServerConnection::create(
            transport,
            self.event_loop.clone(),
            Box::new(ClientOfTab {
                tabs: self.weak_self.clone(),
                tab_id,
                client_id,
            }),
            mixer,
            self.capture_devices.clone(),
            self.audio_devices.clone(),
        );
        connection.set_capture_permitted(self.tabs_with_capture_permission.borrow().contains(&tab_id));
        if let Some(tab) = self.tabs.borrow_mut().get_mut(&tab_id) {
            tab.connections.insert(client_id, connection);
        }
    }

    fn client_disconnected(&self, tab_id: u64, client_id: u64) {
        let (connection, closed_tab) = {
            let mut tabs = self.tabs.borrow_mut();
            let Some(tab) = tabs.get_mut(&tab_id) else {
                return;
            };
            let connection = tab.connections.remove(&client_id);
            let is_unused = tab.connections.is_empty();
            (connection, is_unused.then(|| tabs.remove(&tab_id)).flatten())
        };
        drop(connection);
        if let Some(tab) = closed_tab {
            tab.mixer.report_every_group_inaudible();
        }
    }

    // Without the permission, the tab's clients do not learn the devices' names, and the capture streams they have are
    // closed.
    pub(crate) fn set_capture_permission(&self, tab_id: u64, granted: bool) {
        {
            let mut tabs_with_capture_permission = self.tabs_with_capture_permission.borrow_mut();
            if granted {
                tabs_with_capture_permission.insert(tab_id);
            } else {
                tabs_with_capture_permission.remove(&tab_id);
            }
        }
        for connection in self.connections_of(tab_id) {
            connection.set_capture_permitted(granted);
        }
    }

    pub(crate) fn set_playback_group_authorization(
        &self,
        tab_id: u64,
        group: PlaybackGroupId,
        authorization: PlaybackGroupAuthorization,
    ) {
        let is_authorized = authorization == PlaybackGroupAuthorization::Authorized;
        set_group_of(&self.authorized_playback_groups, tab_id, group, is_authorized);
        if let Some(mixer) = self.mixer_of(tab_id) {
            mixer.set_group_authorization(group, authorization);
        }
    }

    pub(crate) fn set_playback_group_mute_state(
        &self,
        tab_id: u64,
        group: PlaybackGroupId,
        mute_state: PlaybackGroupMuteState,
    ) {
        let is_muted = mute_state == PlaybackGroupMuteState::Muted;
        set_group_of(&self.muted_playback_groups, tab_id, group, is_muted);
        if let Some(mixer) = self.mixer_of(tab_id) {
            mixer.set_group_mute_state(group, mute_state);
        }
    }

    fn report_capture_activity(&self, tab_id: u64, group: PlaybackGroupId, capturing: bool) {
        self.post(browser_messages::CaptureActivityChanged {
            tab_id,
            group,
            capturing,
        });
    }
}

fn groups_of(groups_by_tab: &GroupsByTab, tab_id: u64) -> HashSet<PlaybackGroupId> {
    groups_by_tab.borrow().get(&tab_id).cloned().unwrap_or_default()
}

fn set_group_of(groups_by_tab: &GroupsByTab, tab_id: u64, group: PlaybackGroupId, is_in_groups: bool) {
    let mut groups_by_tab = groups_by_tab.borrow_mut();
    let groups = groups_by_tab.entry(tab_id).or_default();
    if is_in_groups {
        groups.insert(group);
    } else {
        groups.remove(&group);
    }
    if groups.is_empty() {
        groups_by_tab.remove(&tab_id);
    }
}

struct ClientOfTab {
    tabs: Weak<Tabs>,
    tab_id: u64,
    client_id: u64,
}

impl ServerConnectionOwner for ClientOfTab {
    fn request_capture_permission(&self, device_id: &ByteString, group: PlaybackGroupId, on_decided: CaptureDecision) {
        let Some(tabs) = self.tabs.upgrade() else {
            on_decided(false);
            return;
        };
        let request = browser_messages::CaptureRequested {
            tab_id: self.tab_id,
            device_id: device_id.clone(),
            group,
        };
        let result = tabs.browser.call_local(request, move |response| {
            on_decided(response.is_ok_and(|response| response.allowed));
        });
        if let Err(unsent) = result {
            unsent.fail();
        }
    }

    fn capture_started(&self, group: PlaybackGroupId) {
        if let Some(tabs) = self.tabs.upgrade()
            && tabs.capture_activity.stream_started(self.tab_id, group)
        {
            tabs.report_capture_activity(self.tab_id, group, true);
        }
    }

    fn capture_stopped(&self, group: PlaybackGroupId) {
        if let Some(tabs) = self.tabs.upgrade()
            && tabs.capture_activity.stream_stopped(self.tab_id, group)
        {
            tabs.report_capture_activity(self.tab_id, group, false);
        }
    }

    fn client_disconnected(&self) {
        if let Some(tabs) = self.tabs.upgrade() {
            tabs.client_disconnected(self.tab_id, self.client_id);
        }
    }
}
