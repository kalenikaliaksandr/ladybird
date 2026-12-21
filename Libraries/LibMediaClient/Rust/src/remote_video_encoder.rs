/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

use crate::client::Client;
use crate::ipc_types::media_server::messages;
use crate::remote_live_picture_source::RemoteLivePictureSource;
use libmedia_rust::codec_id::CodecID;
use std::cell::RefCell;
use std::rc::Rc;

pub struct RemoteVideoEncoder {
    client: RefCell<Option<Rc<Client>>>,
    id: u64,
}

impl RemoteVideoEncoder {
    pub fn create(source: &RemoteLivePictureSource, id: u64, codec_id: CodecID) -> Rc<Self> {
        let client = &source.client;
        let encoder = Rc::new(Self {
            client: RefCell::new(Some(client.clone())),
            id,
        });
        client.register_video_encoder(&encoder);
        client.ensure_encoded_frame_feed();
        client.post(messages::CreateVideoEncoder {
            encoder_id: id,
            codec_id,
            picture_source_id: source.id,
        });
        encoder
    }

    pub fn id(&self) -> u64 {
        self.id
    }

    pub(crate) fn connection_lost(&self) {
        self.client.borrow_mut().take();
    }
}

impl Drop for RemoteVideoEncoder {
    fn drop(&mut self) {
        if let Some(client) = self.client.get_mut().take() {
            client.unregister_video_encoder(self.id);
            if client.is_open() {
                client.post(messages::DestroyVideoEncoder { encoder_id: self.id });
            }
        }
    }
}
