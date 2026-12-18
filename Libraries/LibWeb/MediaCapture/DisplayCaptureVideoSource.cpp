/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

#include <AK/Math.h>
#include <LibGC/WeakInlines.h>
#include <LibWeb/Crypto/Crypto.h>
#include <LibWeb/HTML/EventLoop/EventLoop.h>
#include <LibWeb/HTML/Scripting/TemporaryExecutionContext.h>
#include <LibWeb/HTML/Window.h>
#include <LibWeb/MediaCapture/DisplayCaptureVideoSource.h>
#include <LibWeb/MediaCapture/MediaStreamTrack.h>

namespace Web::MediaCapture {

ErrorOr<NonnullRefPtr<DisplayCaptureVideoSource>> DisplayCaptureVideoSource::create(HTML::Window& window, u64 session_id, ScreenCapture::SurfaceKind surface_kind, ScreenCapture::StreamConfiguration const& configuration, OnStarted on_started)
{
    auto stream = TRY(ScreenCaptureStream::open(session_id, configuration));
    auto source = adopt_ref(*new DisplayCaptureVideoSource(window, surface_kind, configuration.show_cursor, move(on_started)));
    // NB: The stream is the source's alone, and says nothing once the source is gone.
    stream->on_opened = [source = source.ptr()](ScreenCapture::SurfaceKind) { source->stream_opened(); };
    stream->on_open_failed = [source = source.ptr()](StartFailure failure) { source->stream_failed_to_open(failure); };
    stream->on_frame = [source = source.ptr()](Media::VideoFrame frame, MonotonicTime captured_at) { source->frame_captured(move(frame), captured_at); };
    stream->on_muted_changed = [source = source.ptr()](bool muted) { source->muted_changed(muted); };
    stream->on_ended = [source = source.ptr()] { source->stream_ended(); };
    source->m_stream = move(stream);
    return source;
}

DisplayCaptureVideoSource::DisplayCaptureVideoSource(HTML::Window& window, ScreenCapture::SurfaceKind surface_kind, bool shows_cursor, OnStarted on_started)
    : m_window(window)
    , m_device_id(Utf16String::from_utf8(Crypto::generate_random_uuid()))
    , m_surface_kind(surface_kind)
    , m_shows_cursor(shows_cursor)
    , m_on_started(move(on_started))
{
}

DisplayCaptureVideoSource::~DisplayCaptureVideoSource() = default;

Optional<double> DisplayCaptureVideoSource::frame_rate() const
{
    auto interval_in_nanoseconds = m_frame_duration.to_nanoseconds();
    if (interval_in_nanoseconds <= 0)
        return {};
    // NB: The interval is a whole number of nanoseconds, which few rates are an exact fraction of, so the rate that the
    //     server captures at is the nearest thousandth of a frame per second.
    auto frames_per_second = 1'000'000'000.0 / static_cast<double>(interval_in_nanoseconds);
    return AK::round(frames_per_second * 1000) / 1000;
}

void DisplayCaptureVideoSource::apply_settings_to(MediaStreamTrack& track) const
{
    track.set_display_capture_settings(m_device_id, m_surface_kind, m_frame_size, frame_rate(), m_shows_cursor);
}

void DisplayCaptureVideoSource::finish_starting(ErrorOr<void, StartFailure> result)
{
    if (auto on_started = exchange(m_on_started, {}))
        on_started(*this, move(result));
}

void DisplayCaptureVideoSource::stream_opened()
{
    NonnullRefPtr protector = *this;
    m_is_open = true;
    if (m_is_muted)
        finish_starting({});
}

void DisplayCaptureVideoSource::stream_failed_to_open(StartFailure failure)
{
    NonnullRefPtr protector = *this;
    finish_starting(failure);
}

void DisplayCaptureVideoSource::frame_captured(Media::VideoFrame frame, MonotonicTime captured_at)
{
    NonnullRefPtr protector = *this;
    auto settings_change = m_frame_size != frame.size() || m_frame_duration != frame.metadata().duration;
    m_frame_size = frame.size();
    m_frame_duration = frame.metadata().duration;
    if (settings_change) {
        for (auto const& track : tracks()) {
            if (track)
                apply_settings_to(*track);
        }
    }
    deliver(move(frame), captured_at);
    finish_starting({});
}

// https://w3c.github.io/mediacapture-screen-share/#closed-and-minimized-display-surfaces
// When display surface enters an inaccessible state that is not necessarily permanent, the user agent MUST queue a task
// on the user interaction task source that sets the muted state of the corresponding media track to true.
// When display surface exits an inaccessible state and becomes accessible, the user agent MUST queue a task on the user
// interaction task source that sets the muted state of the corresponding media track to false.
void DisplayCaptureVideoSource::muted_changed(bool muted)
{
    NonnullRefPtr protector = *this;
    m_is_muted = muted;
    if (muted && m_is_open)
        finish_starting({});

    auto window = m_window.ptr();
    if (!window)
        return;
    // NB: The tracks of the source at the time the task runs are muted, which includes a clone made meanwhile.
    HTML::queue_global_task(HTML::Task::Source::UserInteraction, window->relevant_settings_object(),
        GC::create_function(window->heap(), GC::captures(NonnullRefPtr { *this }, GC::Ref { *window }, muted), [](auto& source, auto& window, auto& muted) {
            HTML::TemporaryExecutionContext execution_context { window->relevant_settings_object(), HTML::TemporaryExecutionContext::CallbacksEnabled::Yes };
            source->set_tracks_muted(muted);
        }));
}

// https://w3c.github.io/mediacapture-screen-share/#closed-and-minimized-display-surfaces
// When a display surface enters an inaccessible state that is permanent (such as the source window closing), the user
// agent MUST queue a task on the user interaction task source that ends the corresponding media track.
// NB: MediaDevices ends the tracks in a task, which they are tied to.
void DisplayCaptureVideoSource::stream_ended()
{
    NonnullRefPtr protector = *this;
    finish_starting(StartFailure::SessionEnded);
    // NB: A track whose document is gone was stopped with it.
    auto window = m_window.ptr();
    if (!window)
        return;
    HTML::TemporaryExecutionContext execution_context { window->relevant_settings_object(), HTML::TemporaryExecutionContext::CallbacksEnabled::Yes };
    end_tracks_for_lost_source();
}

void DisplayCaptureVideoSource::did_lose_last_track()
{
    // Nothing shows the display any more, so its stream closes.
    if (auto stream = move(m_stream))
        stream->close();
}

}
