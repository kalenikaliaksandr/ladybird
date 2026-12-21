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
use libmediaclient_rust::remote_live_source::RemoteLiveSource;

use super::media_thread::{MediaThread, run_on_media_thread};
use super::receiver::{AudioReceiver, Receiver, ReceiverMedia, VideoReceiver};
use super::sender::{EncodedVideoFrame, FrameFeed, Sender, SenderMedia};
use super::transform::{FfiFrameTransform, FfiTransformableFrame, TransformedFrame, codec_from_ffi};
use super::video_source::{VideoPlayback, VideoSource};
use crate::ipc_types::web_rtcclient_server::messages as webrtc_client;
use crate::web_audio::control_message::FfiSharedCppObject;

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
unsafe fn start_sender(sender: FfiSender, feed: FrameFeed, media: SenderMedia) {
    // SAFETY: The caller vouches for the worker.
    let transform = unsafe { sender.transform.acquire() };
    let sender_id = sender.sender_id;
    let sender = Sender::new(sender_id, feed, sender.ssrc, sender.payload_type, transform, media);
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
    unsafe { start_sender(sender, FrameFeed::Encoder(encoder_id), SenderMedia::audio()) };
}

/// Has the sender send the frames that it is fed from now on, on a timeline that begins with the first.
///
/// # Safety
///
/// The sender's transform must have no worker, or a live one.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn web_rtc_media_thread_start_video_sender(sender: FfiSender, codec: u8) {
    let codec = codec_from_ffi(codec).expect("a video sender has a codec");
    // SAFETY: The caller vouches for the worker.
    unsafe { start_sender(sender, FrameFeed::None, SenderMedia::video(codec)) };
}

#[unsafe(no_mangle)]
pub extern "C" fn web_rtc_media_thread_stop_sender(sender_id: u64) {
    run_on_media_thread(move |thread| {
        thread.router.senders.remove(&sender_id);
    });
}

/// Has the sender send the frames of the encoder or of the video source, from a key frame on, in place of those it was
/// fed before. Zero stands for neither, and at most one of the two may be given.
#[unsafe(no_mangle)]
pub extern "C" fn web_rtc_media_thread_feed_video_sender_from(sender_id: u64, encoder_id: u64, video_source_id: u64) {
    let feed = match (encoder_id, video_source_id) {
        (0, 0) => FrameFeed::None,
        (0, video_source_id) => FrameFeed::VideoSource(video_source_id),
        (encoder_id, _) => FrameFeed::Encoder(encoder_id),
    };
    run_on_media_thread(move |thread| thread.router.feed_video_sender_from(sender_id, feed));
}

#[unsafe(no_mangle)]
pub extern "C" fn web_rtc_media_thread_request_key_frame_for_sender(sender_id: u64) {
    run_on_media_thread(move |thread| thread.router.request_key_frame_for_sender(sender_id));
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

#[repr(C)]
pub struct FfiReceiver {
    pc_id: u64,
    receiver_id: u64,
    transform: FfiFrameTransform,
}

/// What the page can learn of a frame that was received, lent for a call. A negative audio level stands for none.
#[repr(C)]
pub struct FfiReceivedFrame<'a> {
    pub(super) pc_id: u64,
    pub(super) receiver_id: u64,
    pub(super) ssrc: u32,
    pub(super) rtp_timestamp: u32,
    pub(super) csrcs: ak::Span<'a, u32>,
    pub(super) audio_level: i32,
    pub(super) csrc_levels: ak::Span<'a, u8>,
}

/// # Safety
///
/// The receiver's transform must have no worker, or a live one.
unsafe fn start_receiver(receiver: FfiReceiver, media: ReceiverMedia) {
    let receiver = Receiver {
        id: receiver.receiver_id,
        pc_id: receiver.pc_id,
        // SAFETY: The caller vouches for the worker.
        transform: unsafe { receiver.transform.acquire() },
        media,
    };
    run_on_media_thread(move |thread| {
        thread.router.receivers.insert(receiver.id, receiver);
    });
}

/// Has the audio that the receiver receives decoded and given to the output.
///
/// # Safety
///
/// The receiver's transform must have no worker, or a live one, and the output must be a live
/// `MediaCapture::AudioFrameFanout`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn web_rtc_media_thread_start_audio_receiver(receiver: FfiReceiver, output: FfiSharedCppObject) {
    // SAFETY: The caller vouches for the output.
    let output = unsafe { output.acquire() }.expect("the output of a receiver is live");
    // SAFETY: The caller vouches for the worker.
    unsafe { start_receiver(receiver, ReceiverMedia::Audio(AudioReceiver::new(output))) };
}

/// Has the video that the receiver receives given to the video source.
///
/// # Safety
///
/// The receiver's transform must have no worker, or a live one.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn web_rtc_media_thread_start_video_receiver(receiver: FfiReceiver, video_source_id: u64) {
    // SAFETY: The caller vouches for the worker.
    unsafe { start_receiver(receiver, ReceiverMedia::Video(VideoReceiver::new(video_source_id))) };
}

#[unsafe(no_mangle)]
pub extern "C" fn web_rtc_media_thread_stop_receiver(receiver_id: u64) {
    run_on_media_thread(move |thread| {
        thread.router.receivers.remove(&receiver_id);
    });
}

/// # Safety
///
/// The transform must have no worker, or a live one.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn web_rtc_media_thread_set_receiver_transform(receiver_id: u64, transform: FfiFrameTransform) {
    // SAFETY: The caller vouches for the worker.
    let transform = unsafe { transform.acquire() };
    run_on_media_thread(move |thread| {
        if let Some(receiver) = thread.router.receivers.get_mut(&receiver_id) {
            receiver.transform = transform;
        }
    });
}

/// Takes a frame that a script transform wrote, on the thread of its worker.
#[unsafe(no_mangle)]
pub extern "C" fn web_rtc_media_thread_take_transformed_frame(transform_id: u64, frame: &FfiTransformableFrame<'_>) {
    if let Some(frame) = TransformedFrame::from_ffi(frame) {
        run_on_media_thread(move |thread| thread.router.take_transformed_frame(transform_id, frame));
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn web_rtc_media_thread_add_video_source(video_source_id: u64) {
    run_on_media_thread(move |thread| {
        thread
            .router
            .video_sources
            .insert(video_source_id, VideoSource::default());
    });
}

#[unsafe(no_mangle)]
pub extern "C" fn web_rtc_media_thread_remove_video_source(video_source_id: u64) {
    run_on_media_thread(move |thread| {
        thread.router.video_sources.remove(&video_source_id);
    });
}

#[unsafe(no_mangle)]
pub extern "C" fn web_rtc_media_thread_request_key_frame_from_video_source(video_source_id: u64) {
    run_on_media_thread(move |thread| thread.router.request_key_frame_from_video_source(video_source_id));
}

/// Gives the video source a frame that no receiver received.
#[unsafe(no_mangle)]
pub extern "C" fn web_rtc_media_thread_deliver_video_frame(
    video_source_id: u64,
    codec: u8,
    is_key_frame: bool,
    captured_at_nanoseconds: i64,
    data: ak::Span<'_, u8>,
) {
    let Some(codec) = codec_from_ffi(codec) else {
        return;
    };
    let frame = EncodedVideoFrame {
        is_key_frame,
        captured_at: MonotonicTime::from_nanoseconds(captured_at_nanoseconds),
    };
    let payload = data.as_slice().to_vec();
    run_on_media_thread(move |thread| {
        thread
            .router
            .deliver_video_frame(video_source_id, codec, &frame, &payload);
    });
}

/// Has the live source of a playback play the video source, from a key frame on.
#[unsafe(no_mangle)]
pub extern "C" fn web_rtc_media_thread_play_video_source(
    video_source_id: u64,
    playback_id: u64,
    live_source: &RemoteLiveSource,
    track_gives_frames: bool,
) {
    let Some(poster) = live_source.encoded_video_poster() else {
        return;
    };
    run_on_media_thread(move |thread| {
        if let Some(source) = thread.router.video_sources.get_mut(&video_source_id) {
            let playback = VideoPlayback {
                poster,
                track_gives_frames,
                needs_key_frame: true,
            };
            source.playbacks.insert(playback_id, playback);
            thread.router.request_key_frame_from_video_source(video_source_id);
        }
    });
}

#[unsafe(no_mangle)]
pub extern "C" fn web_rtc_media_thread_set_video_playback_gets_frames(
    video_source_id: u64,
    playback_id: u64,
    track_gives_frames: bool,
) {
    run_on_media_thread(move |thread| {
        let source = thread.router.video_sources.get_mut(&video_source_id);
        if let Some(playback) = source.and_then(|source| source.playbacks.get_mut(&playback_id)) {
            playback.track_gives_frames = track_gives_frames;
        }
    });
}

#[unsafe(no_mangle)]
pub extern "C" fn web_rtc_media_thread_stop_video_playback(video_source_id: u64, playback_id: u64) {
    run_on_media_thread(move |thread| {
        if let Some(source) = thread.router.video_sources.get_mut(&video_source_id) {
            source.playbacks.remove(&playback_id);
        }
    });
}
