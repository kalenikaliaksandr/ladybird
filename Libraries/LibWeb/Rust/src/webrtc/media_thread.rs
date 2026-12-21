/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! The thread that the encoded frames of the process's calls pass through, so that a page that keeps the main thread
//! busy doesn't hold them up.

use std::sync::OnceLock;
use std::sync::mpsc::{Sender as JobSender, channel};

use libipc_rust::cpp_connection::{FfiThreadSafeMessagePoster, ThreadSafeMessagePoster};
use libipc_rust::transport::Transport;
use libipc_rust::wire::Misbehavior;
use libipc_rust::{DispatcherSlot, TransportHandle};

use crate::ipc_types::web_rtcclient_server::messages as webrtc_client;
use crate::ipc_types::{web_rtcmedia_client, web_rtcmedia_server};

type WebRTCClientDispatcher = DispatcherSlot<web_rtcmedia_client::Endpoint, web_rtcmedia_server::Endpoint>;

type Job = Box<dyn FnOnce(&mut MediaThread) + Send>;

unsafe extern "C" {
    fn web_rtc_media_thread_request_key_frame_on_main_thread(pc_id: u64, sender_id: u64);
}

fn run_on_media_thread(job: impl FnOnce(&mut MediaThread) + Send + 'static) {
    static JOBS: OnceLock<JobSender<Job>> = OnceLock::new();
    let _ = JOBS.get_or_init(start_media_thread).send(Box::new(job));
}

fn start_media_thread() -> JobSender<Job> {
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
struct MediaThread {
    webrtc_client: Option<WebRTCClientDispatcher>,
    router: FrameRouter,
}

impl MediaThread {
    fn connect_to_webrtc_client(&mut self, media: Transport) {
        let (_, dispatcher) = WebRTCClientDispatcher::connect(media, || {
            run_on_media_thread(|thread| {
                if let Some(webrtc_client) = &thread.webrtc_client {
                    webrtc_client.dispatch_arrived(&mut thread.router);
                }
            });
        });
        self.webrtc_client = Some(dispatcher);
    }

    fn disconnect_from_webrtc_client(&mut self) {
        self.webrtc_client = None;
    }
}

#[derive(Default)]
struct FrameRouter;

impl web_rtcmedia_client::Handler for FrameRouter {
    fn on_key_frame_requested(
        &mut self,
        message: web_rtcmedia_client::messages::OnKeyFrameRequested,
    ) -> Result<(), Misbehavior> {
        // SAFETY: The function takes any IDs.
        unsafe { web_rtc_media_thread_request_key_frame_on_main_thread(message.pc_id, message.sender_id) };
        Ok(())
    }

    fn peer_disconnected(&mut self) {}
}

/// Connects the thread to a new WebRTCClient, in place of any before it.
///
/// # Safety
///
/// `webrtc_client` must hold one reference to a live `IPC::ThreadSafeMessagePoster`, which the caller gives up.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn web_rtc_media_thread_connect(webrtc_client: FfiThreadSafeMessagePoster) {
    // SAFETY: The caller gives up the reference.
    let webrtc_client = unsafe { ThreadSafeMessagePoster::adopt(webrtc_client) };
    let (media, handle) = match Transport::create_paired() {
        Ok(pair) => pair,
        Err(error) => {
            ak::dbgln!("WebRTC: Unable to connect the media thread: {error}");
            return;
        }
    };
    let _ = webrtc_client.try_post(webrtc_client::ConnectMediaThread {
        handle: TransportHandle(handle),
    });
    run_on_media_thread(move |thread| thread.connect_to_webrtc_client(media));
}

#[unsafe(no_mangle)]
pub extern "C" fn web_rtc_media_thread_disconnect() {
    run_on_media_thread(MediaThread::disconnect_from_webrtc_client);
}
