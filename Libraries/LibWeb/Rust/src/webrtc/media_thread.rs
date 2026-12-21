/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! The thread that the encoded frames of the process's calls pass through, so that a page that keeps the main thread
//! busy doesn't hold them up. The main thread says where the frames of each encoder and receiver go, and never sees
//! them.

use std::sync::OnceLock;
use std::sync::mpsc::{Sender as JobSender, channel};

use libipc_rust::DispatcherSlot;
use libipc_rust::cpp_connection::ThreadSafeMessagePoster;
use libipc_rust::transport::Transport;
use libmediaclient_rust::encoded_frame_feed::set_encoded_frame_feed_reader;

use super::router::FrameRouter;
use crate::ipc_types::{encoded_frame_feed_client, encoded_frame_feed_server};
use crate::ipc_types::{web_rtcmedia_client, web_rtcmedia_server};

type FeedDispatcher = DispatcherSlot<encoded_frame_feed_client::Endpoint, encoded_frame_feed_server::Endpoint>;
type WebRTCClientDispatcher = DispatcherSlot<web_rtcmedia_client::Endpoint, web_rtcmedia_server::Endpoint>;

type Job = Box<dyn FnOnce(&mut MediaThread) + Send>;

pub(super) fn run_on_media_thread(job: impl FnOnce(&mut MediaThread) + Send + 'static) {
    static JOBS: OnceLock<JobSender<Job>> = OnceLock::new();
    let _ = JOBS.get_or_init(start_media_thread).send(Box::new(job));
}

fn start_media_thread() -> JobSender<Job> {
    set_encoded_frame_feed_reader(|feed| run_on_media_thread(move |thread| thread.read_encoded_frame_feed(feed)));
    let (sender, jobs) = channel::<Job>();
    std::thread::Builder::new()
        .name("WebRTCMedia".into())
        .spawn(move || {
            let mut thread = MediaThread::default();
            while let Ok(job) = jobs.recv() {
                job(&mut thread);
            }
        })
        .expect("a thread can be started");
    sender
}

#[derive(Default)]
pub(super) struct MediaThread {
    encoded_frame_feed: Option<FeedDispatcher>,
    webrtc_client: Option<WebRTCClientDispatcher>,
    pub(super) router: FrameRouter,
}

impl MediaThread {
    fn read_encoded_frame_feed(&mut self, feed: Transport) {
        let (connection, dispatcher) = FeedDispatcher::connect(feed, || {
            run_on_media_thread(|thread| {
                if let Some(feed) = &thread.encoded_frame_feed {
                    feed.dispatch_arrived(&mut thread.router);
                }
            });
        });
        self.router.encoded_frame_feed = Some(connection);
        self.encoded_frame_feed = Some(dispatcher);
    }

    pub(super) fn connect_to_webrtc_client(&mut self, poster: ThreadSafeMessagePoster, media: Transport) {
        let (_, dispatcher) = WebRTCClientDispatcher::connect(media, || {
            run_on_media_thread(|thread| {
                if let Some(webrtc_client) = &thread.webrtc_client {
                    webrtc_client.dispatch_arrived(&mut thread.router);
                }
            });
        });
        self.router.webrtc_client = Some(poster);
        self.webrtc_client = Some(dispatcher);
    }

    pub(super) fn disconnect_from_webrtc_client(&mut self) {
        self.router.webrtc_client = None;
        self.webrtc_client = None;
    }
}
