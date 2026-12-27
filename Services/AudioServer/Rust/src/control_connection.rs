/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

use crate::backend::Backend;
use crate::ipc_types::audio_server_control::{self, messages};
use crate::ipc_types::audio_server_control_client;
use crate::playback_stream_mixer::{PlaybackGroupAuthorization, PlaybackGroupMuteState};
use crate::tabs::Tabs;
use libaudio_rust::audio_devices::AudioDevices;
use libcore_rust::event_loop_handle::{EventLoopHandle, LoopBoundWeak};
use libipc_rust::transport::Transport;
use libipc_rust::wire::Misbehavior;
use libipc_rust::{Connection, DispatcherSlot, Reply};
use std::rc::{Rc, Weak};
use std::sync::Arc;

pub(crate) type BrowserConnection = Connection<audio_server_control::Endpoint, audio_server_control_client::Endpoint>;
type BrowserDispatcherSlot = DispatcherSlot<audio_server_control::Endpoint, audio_server_control_client::Endpoint>;

// The control plane of the AudioServer, spoken only by the Browser over the initial socket. It brokers one playback
// connection per client process; the server exits when the Browser drops it, which it does with the renderer it serves.
pub(crate) struct ControlConnection {
    dispatcher: BrowserDispatcherSlot,
    tabs: Rc<Tabs>,
}

impl ControlConnection {
    // The messages of the connection are dispatched on the event loop, whose thread this must be.
    pub(crate) fn create(
        transport: Transport,
        event_loop: EventLoopHandle,
        backend: Rc<dyn Backend>,
    ) -> Rc<ControlConnection> {
        let audio_devices = Rc::new(AudioDevices::default());
        let control_connection = Rc::new_cyclic(|weak_self: &Weak<ControlConnection>| {
            let weak_self = LoopBoundWeak::new(event_loop.clone(), weak_self.clone());
            let (connection, dispatcher) = BrowserDispatcherSlot::connect(transport, move || {
                weak_self.post(|control_connection| control_connection.dispatch());
            });
            ControlConnection {
                dispatcher,
                tabs: Tabs::create(event_loop.clone(), connection, backend.clone(), audio_devices.clone()),
            }
        });
        let audio_devices = LoopBoundWeak::new(event_loop, Rc::downgrade(&audio_devices));
        backend.watch_devices(Arc::new(move |list| {
            if let Some(audio_devices) = audio_devices.upgrade() {
                audio_devices.report_list(list);
            }
        }));
        control_connection
    }

    fn dispatch(self: &Rc<Self>) {
        let mut handler = Rc::clone(self);
        self.dispatcher.dispatch_arrived(&mut handler);
    }
}

impl audio_server_control::Handler for Rc<ControlConnection> {
    fn connect_new_client(
        &mut self,
        message: messages::ConnectNewClient,
        reply: Reply<messages::ConnectNewClientResponse>,
    ) -> Result<(), Misbehavior> {
        match message.client.into_transport() {
            Ok(transport) => self.tabs.connect_client(message.tab_id, transport),
            Err(error) => ak::dbgln!("Failed to connect an audio client: {error}"),
        }
        reply.send(messages::ConnectNewClientResponse);
        Ok(())
    }

    fn set_capture_permission(
        &mut self,
        message: messages::SetCapturePermission,
    ) -> Result<messages::SetCapturePermissionResponse, Misbehavior> {
        self.tabs.set_capture_permission(message.tab_id, message.granted);
        Ok(messages::SetCapturePermissionResponse)
    }

    fn authorize_playback_group(
        &mut self,
        message: messages::AuthorizePlaybackGroup,
    ) -> Result<messages::AuthorizePlaybackGroupResponse, Misbehavior> {
        self.tabs.set_playback_group_authorization(
            message.tab_id,
            message.group,
            PlaybackGroupAuthorization::Authorized,
        );
        Ok(messages::AuthorizePlaybackGroupResponse)
    }

    fn revoke_playback_group(&mut self, message: messages::RevokePlaybackGroup) -> Result<(), Misbehavior> {
        self.tabs.set_playback_group_authorization(
            message.tab_id,
            message.group,
            PlaybackGroupAuthorization::Unauthorized,
        );
        Ok(())
    }

    fn mute_playback_group(&mut self, message: messages::MutePlaybackGroup) -> Result<(), Misbehavior> {
        self.tabs
            .set_playback_group_mute_state(message.tab_id, message.group, PlaybackGroupMuteState::Muted);
        Ok(())
    }

    fn unmute_playback_group(&mut self, message: messages::UnmutePlaybackGroup) -> Result<(), Misbehavior> {
        self.tabs
            .set_playback_group_mute_state(message.tab_id, message.group, PlaybackGroupMuteState::Unmuted);
        Ok(())
    }

    fn peer_disconnected(&mut self) {
        libcore_rust::process::terminate_immediately(0);
    }
}
