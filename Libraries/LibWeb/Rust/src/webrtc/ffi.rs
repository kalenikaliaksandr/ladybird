/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! What the main thread and the threads of workers ask of the media thread.

use ak::time::MonotonicTime;
use libipc_rust::TransportHandle;
use libipc_rust::cpp_connection::{FfiThreadSafeMessagePoster, ThreadSafeMessagePoster};
use libipc_rust::transport::Transport;

use super::media_thread::{MediaThread, run_on_media_thread};
use super::sender::{EncodedVideoFrame, Sender, SenderMedia};
use super::transform::FfiFrameTransform;
use crate::ipc_types::web_rtcclient_server::messages as webrtc_client;

#[repr(C)]
pub struct FfiSender {
    sender_id: u64,
    ssrc: u32,
    payload_type: u8,
    transform: FfiFrameTransform,
}

/// # Safety
///
/// The sender's transform must have no worker, or a live one.
unsafe fn start_sender(sender: FfiSender, encoder_id: Option<u64>, media: SenderMedia) {
    // SAFETY: The caller vouches for the worker.
    let transform = unsafe { sender.transform.acquire() };
    let sender_id = sender.sender_id;
    let sender = Sender::new(
        sender_id,
        encoder_id,
        sender.ssrc,
        sender.payload_type,
        transform,
        media,
    );
    run_on_media_thread(move |thread| thread.router.add_sender(sender_id, sender));
}

/// Has the thread send its frames through a new connection to a WebRTCClient, in place of any before it.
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
    run_on_media_thread(move |thread| thread.connect_to_webrtc_client(webrtc_client, media));
}

#[unsafe(no_mangle)]
pub extern "C" fn web_rtc_media_thread_disconnect() {
    run_on_media_thread(MediaThread::disconnect_from_webrtc_client);
}

/// Has the sender send the encoder's packets, on a timeline that begins with the first.
///
/// # Safety
///
/// The sender's transform must have no worker, or a live one.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn web_rtc_media_thread_start_audio_sender(sender: FfiSender, encoder_id: u64) {
    // SAFETY: The caller vouches for the worker.
    unsafe { start_sender(sender, Some(encoder_id), SenderMedia::audio()) };
}

/// Has the sender send the frames it is given from now on, on a timeline that begins with the first.
///
/// # Safety
///
/// The sender's transform must have no worker, or a live one.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn web_rtc_media_thread_start_video_sender(sender: FfiSender, codec: u8) {
    // SAFETY: The caller vouches for the worker.
    unsafe { start_sender(sender, None, SenderMedia::video(codec)) };
}

#[unsafe(no_mangle)]
pub extern "C" fn web_rtc_media_thread_stop_sender(sender_id: u64) {
    run_on_media_thread(move |thread| {
        thread.router.senders.remove(&sender_id);
    });
}

/// Has the sender send the encoder's frames, from a key frame on, in place of those of the encoder before it. Zero
/// stands for no encoder.
#[unsafe(no_mangle)]
pub extern "C" fn web_rtc_media_thread_feed_video_sender_from(sender_id: u64, encoder_id: u64) {
    run_on_media_thread(move |thread| {
        let encoder_id = (encoder_id != 0).then_some(encoder_id);
        thread.router.feed_video_sender_from(sender_id, encoder_id);
    });
}

/// Has the sender send a frame that no encoder of this process made. The sender must have no encoder, and the first
/// frame must be a key frame.
#[unsafe(no_mangle)]
pub extern "C" fn web_rtc_media_thread_send_video_frame(
    sender_id: u64,
    is_key_frame: bool,
    captured_at_nanoseconds: i64,
    data: ak::Span<'_, u8>,
) {
    let frame = EncodedVideoFrame {
        is_key_frame,
        captured_at: MonotonicTime::from_nanoseconds(captured_at_nanoseconds),
    };
    let payload = data.as_slice().to_vec();
    run_on_media_thread(move |thread| {
        if let Some(sender) = thread.router.senders.get_mut(&sender_id) {
            sender.take_video(thread.router.webrtc_client.as_ref(), &frame, payload);
        }
    });
}

#[unsafe(no_mangle)]
pub extern "C" fn web_rtc_media_thread_request_key_frame(pc_id: u64, sender_id: u64) {
    run_on_media_thread(move |thread| thread.router.request_key_frame(pc_id, sender_id));
}

/// # Safety
///
/// The transform must have no worker, or a live one.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn web_rtc_media_thread_set_sender_transform(sender_id: u64, transform: FfiFrameTransform) {
    // SAFETY: The caller vouches for the worker.
    let transform = unsafe { transform.acquire() };
    run_on_media_thread(move |thread| {
        if let Some(sender) = thread.router.senders.get_mut(&sender_id) {
            sender.transform = transform;
        }
    });
}

/// Takes a frame that a sender's script transform wrote, on the thread of its worker. The pipeline is zero if the frame
/// doesn't tell, as audio frames don't.
#[unsafe(no_mangle)]
pub extern "C" fn web_rtc_media_thread_send_transformed_frame(
    transform_id: u64,
    sender_pipeline: u64,
    rtp_timestamp: u32,
    data: ak::Span<'_, u8>,
) {
    let payload = data.as_slice().to_vec();
    let pipeline = (sender_pipeline != 0).then_some(sender_pipeline);
    run_on_media_thread(move |thread| {
        thread
            .router
            .send_transformed_frame(transform_id, pipeline, rtp_timestamp, payload);
    });
}
