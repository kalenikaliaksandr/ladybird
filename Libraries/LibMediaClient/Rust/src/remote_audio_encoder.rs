/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

use crate::client::Client;
use crate::ipc_types::media_server::messages;
use crate::remote_live_audio_source::RemoteLiveAudioSource;
use libmedia_rust::codec_id::CodecID;
use std::rc::Rc;

pub struct RemoteAudioEncoder {
    client: Rc<Client>,
    pub(crate) id: u64,
    on_refused: Box<dyn Fn()>,
}

impl RemoteAudioEncoder {
    pub fn create(source: &RemoteLiveAudioSource, id: u64, codec_id: CodecID, on_refused: Box<dyn Fn()>) -> Rc<Self> {
        let client = &source.client;
        let encoder = Rc::new(Self {
            client: client.clone(),
            id,
            on_refused,
        });
        client.register_audio_encoder(&encoder);
        client.ensure_encoded_frame_feed();
        client.post(messages::CreateAudioEncoder {
            encoder_id: id,
            codec_id,
            audio_source_id: source.id,
        });
        encoder
    }

    pub(crate) fn refused(&self) {
        (self.on_refused)();
    }
}

impl Drop for RemoteAudioEncoder {
    fn drop(&mut self) {
        self.client.unregister_audio_encoder(self.id);
        if self.client.is_open() {
            self.client.post(messages::DestroyAudioEncoder { encoder_id: self.id });
        }
    }
}
