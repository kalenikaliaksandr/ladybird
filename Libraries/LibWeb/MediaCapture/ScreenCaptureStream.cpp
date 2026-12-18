/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

#include <AK/ByteString.h>
#include <AK/NeverDestroyed.h>
#include <AK/NumericLimits.h>
#include <AK/WeakPtr.h>
#include <LibCore/AnonymousBuffer.h>
#include <LibCore/Handle.h>
#include <LibIPC/TransportHandleFFI.h>
#include <LibMediaCodecs/VideoSurface.h>
#include <LibWeb/MediaCapture/ScreenCaptureStream.h>

#ifdef AK_OS_MACOS
#    include <LibCore/IOSurface.h>
#endif

namespace Web::MediaCapture {

namespace RustFFI = ScreenCapture::RustFFI;

static_assert(to_underlying(RustFFI::FfiSurfaceKind::Monitor) == to_underlying(ScreenCapture::SurfaceKind::Monitor));
static_assert(to_underlying(RustFFI::FfiSurfaceKind::Window) == to_underlying(ScreenCapture::SurfaceKind::Window));
static_assert(to_underlying(RustFFI::FfiOpenFailure::SessionEnded) == to_underlying(ScreenCaptureStream::OpenFailure::SessionEnded));
static_assert(to_underlying(RustFFI::FfiOpenFailure::TooManyStreams) == to_underlying(ScreenCaptureStream::OpenFailure::TooManyStreams));
static_assert(to_underlying(RustFFI::FfiOpenFailure::Failed) == to_underlying(ScreenCaptureStream::OpenFailure::Failed));
static_assert(to_underlying(RustFFI::FfiOpenFailure::ServerGone) == to_underlying(ScreenCaptureStream::OpenFailure::ServerGone));

// A connection serves the thread that made it.
static thread_local NeverDestroyed<ScreenCaptureStream::TransportFactory> s_transport_factory;

void ScreenCaptureStream::set_transport_factory(TransportFactory factory)
{
    *s_transport_factory = move(factory);
}

ErrorOr<void> ScreenCaptureStream::hand_transport_to_rust(Function<void(LadybirdIPCTransportHandle)> const& hand_over)
{
    if (!*s_transport_factory)
        return Error::from_string_literal("No screen capture server transport factory is installed");
    auto handle = TRY((*s_transport_factory)());
    return handle.hand_over_to_rust(hand_over);
}

static RustFFI::FfiStreamConfiguration configuration_to_ffi(ScreenCapture::StreamConfiguration const& configuration)
{
    return {
        .has_max_width = configuration.max_width.has_value(),
        .max_width = configuration.max_width.value_or(0),
        .has_max_height = configuration.max_height.has_value(),
        .max_height = configuration.max_height.value_or(0),
        .has_max_frame_rate = configuration.max_frame_rate.has_value(),
        .max_frame_rate = configuration.max_frame_rate.value_or(0),
        .show_cursor = configuration.show_cursor,
    };
}

static Media::VideoFrameMetadata metadata_of(RustFFI::FfiLentFrame const& frame)
{
    Media::VideoFrameMetadata metadata;
    metadata.timestamp = AK::SharedMemoryCodec<AK::Duration>::decode(frame.timestamp).value_or(AK::Duration::zero());
    metadata.duration = AK::SharedMemoryCodec<AK::Duration>::decode(frame.duration).value_or(AK::Duration::zero());
    metadata.size = { frame.width, frame.height };
    metadata.bit_depth = frame.bit_depth;
    metadata.subsampling = Media::Subsampling { frame.subsampling_x, frame.subsampling_y };
    metadata.color_metadata = Media::color_metadata_from_ffi(frame.color_metadata);
    if (frame.has_alpha_type)
        metadata.alpha_type = static_cast<Gfx::AlphaType>(frame.alpha_type);
    return metadata;
}

// Takes over the frame's shared memory, or retains its surface.
static ErrorOr<Media::VideoFramePixels> adopt_pixels(RustFFI::FfiLentFrame const& frame)
{
    if (frame.shared_memory != -1) {
#if defined(AK_OS_WINDOWS)
        auto handle = Core::Handle::adopt(reinterpret_cast<Core::Handle::NativeType>(frame.shared_memory));
#else
        auto handle = Core::Handle::adopt(static_cast<int>(frame.shared_memory));
#endif
        if (frame.shared_memory_size > NumericLimits<size_t>::max())
            return Error::from_string_literal("The frame's shared memory is larger than this process can map");
        auto buffer = TRY(Core::AnonymousBuffer::create_from_handle(move(handle), static_cast<size_t>(frame.shared_memory_size)));
        // NB: The server says how large the memory is, which it is not to be trusted with before the pixels are read.
        TRY(buffer.validate_backing_size());
        return Media::VideoFramePixels { move(buffer) };
    }
#if defined(AK_OS_MACOS)
    if (frame.surface)
        return Media::VideoFramePixels { TRY(Media::VideoSurface::create(Core::IOSurfaceHandle::from_ref(frame.surface))) };
#endif
    return Error::from_string_literal("The frame has no pixels that this process can hold");
}

// Takes over the frame's shared memory and its loan, which the storage of the frame gives back to the server once the
// last copy of the frame is dropped.
static Optional<Media::VideoFrame> adopt_lent_frame(RustFFI::FfiLentFrame const& lent_frame)
{
    auto* loan = lent_frame.loan;
    auto pixels = adopt_pixels(lent_frame);
    if (pixels.is_error()) {
        dbgln("ScreenCaptureStream: Giving back a frame whose pixels can't be held: {}", pixels.error());
        RustFFI::screen_capture_frame_loan_release(loan);
        return {};
    }
    auto storage = adopt_ref(*new Media::VideoFrameStorage(pixels.release_value(), lent_frame.sender_id, [loan] {
        RustFFI::screen_capture_frame_loan_release(loan);
    }));
    auto frame = Media::VideoFrame::create(metadata_of(lent_frame), move(storage));
    if (frame.is_error()) {
        dbgln("ScreenCaptureStream: Giving back a frame that can't be made: {}", frame.error());
        return {};
    }
    return frame.release_value();
}

// NB: The callbacks hold the stream while they run, as the holder of the stream may let go of it from one.
struct WeakStream {
    AK_ALLOC_WITH_KMALLOC;

    WeakPtr<ScreenCaptureStream> stream;
};

ErrorOr<NonnullRefPtr<ScreenCaptureStream>> ScreenCaptureStream::open(u64 session_id, ScreenCapture::StreamConfiguration const& configuration)
{
    auto stream = adopt_ref(*new ScreenCaptureStream);
    RustFFI::FfiStreamEvents events {
        .context = new WeakStream { stream->make_weak_ptr() },
        .opened = [](void* context, RustFFI::FfiSurfaceKind kind) {
            if (auto stream = static_cast<WeakStream*>(context)->stream.strong_ref(); stream && stream->on_opened)
                stream->on_opened(static_cast<ScreenCapture::SurfaceKind>(kind)); },
        .open_failed = [](void* context, RustFFI::FfiOpenFailure failure) {
            if (auto stream = static_cast<WeakStream*>(context)->stream.strong_ref(); stream && stream->on_open_failed)
                stream->on_open_failed(static_cast<OpenFailure>(failure)); },
        .frame_captured = [](void* context, RustFFI::FfiLentFrame const* lent_frame) {
            // NB: The frame's shared memory and loan are taken over first, even for a stream that is gone.
            auto frame = adopt_lent_frame(*lent_frame);
            auto stream = static_cast<WeakStream*>(context)->stream.strong_ref();
            if (frame.has_value() && stream && stream->on_frame)
                stream->on_frame(frame.release_value(), MonotonicTime {} + AK::Duration::from_nanoseconds(lent_frame->captured_at_in_nanoseconds)); },
        .muted_changed = [](void* context, bool muted) {
            if (auto stream = static_cast<WeakStream*>(context)->stream.strong_ref(); stream && stream->on_muted_changed)
                stream->on_muted_changed(muted); },
        .ended = [](void* context) {
            if (auto stream = static_cast<WeakStream*>(context)->stream.strong_ref(); stream && stream->on_ended)
                stream->on_ended(); },
        .destroy = [](void* context) { delete static_cast<WeakStream*>(context); },
    };
    stream->m_stream = RustFFI::screen_capture_stream_open(session_id, configuration_to_ffi(configuration), events);
    if (!stream->m_stream)
        return Error::from_string_literal("The screen capture server would not take the stream configuration");
    return stream;
}

ScreenCaptureStream::~ScreenCaptureStream()
{
    revoke_weak_ptrs();
    if (m_stream)
        RustFFI::screen_capture_stream_release(m_stream);
}

ErrorOr<void> ScreenCaptureStream::reconfigure(ScreenCapture::StreamConfiguration const& configuration)
{
    if (!RustFFI::screen_capture_stream_reconfigure(m_stream, configuration_to_ffi(configuration)))
        return Error::from_string_literal("The screen capture server would not take the stream configuration");
    return {};
}

void ScreenCaptureStream::close()
{
    RustFFI::screen_capture_stream_close(m_stream);
}

}

void ScreenCapture::RustFFI::screen_capture_client_request_transport(void* receiver, void (*receive)(void* receiver, LadybirdIPCTransportHandle handle), void (*fail)(void* receiver, ReadonlyBytes error))
{
    auto result = Web::MediaCapture::ScreenCaptureStream::hand_transport_to_rust([&](LadybirdIPCTransportHandle handle) {
        receive(receiver, handle);
    });
    if (result.is_error()) {
        auto description = ByteString::formatted("{}", result.error());
        fail(receiver, description.bytes());
    }
}
