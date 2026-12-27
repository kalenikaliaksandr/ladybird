/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

#include <LibCamera/Devices.h>
#include <LibCamera/StreamRequest.h>
#include <LibGC/Heap.h>
#include <LibGC/Root.h>
#include <LibGC/Weak.h>
#include <LibScreenCapture/DisplayCaptureRequest.h>
#include <LibWeb/DOM/Document.h>
#include <LibWeb/HTML/Scripting/Environments.h>
#include <LibWeb/HTML/Window.h>
#include <LibWeb/MediaCapture/CameraVideoSource.h>
#include <LibWeb/MediaCapture/DisplayCaptureVideoSource.h>
#include <LibWeb/MediaCapture/MediaDevices.h>
#include <LibWeb/MediaCapture/MediaStreamTrack.h>
#include <LibWeb/Page/Page.h>
#include <LibWebCommon/Bindings/MediaDeviceInfo.h>

GC_UNTRACED_CAPTURE(ScreenCapture::StreamConfiguration);

namespace Web::MediaCapture {

// Bindings/Rust/src/media_capture/media_devices.rs shares these layouts.
struct DeviceABI {
    FlatPtr dom_device_id;
    FlatPtr label;
    FlatPtr group_id;
    bool is_default;
};

// A limit of zero is no limit.
struct DisplayMediaRequest {
    bool offers_monitors;
    bool shows_cursor;
    u32 max_width;
    u32 max_height;
    double max_frame_rate;
};

enum class DeviceAccess : u8 {
    Granted,
    NotPermitted,
    NotReadable,
    Failed,
};

using OnDevice = void (*)(void* devices, DeviceABI);
using OnCameraOpened = void (*)(GC::Cell* opening, DeviceAccess, CameraVideoSource*, Camera::StreamRequest settings);
using OnDisplayGranted = void (*)(GC::Cell* selection, u64 session_id, ScreenCapture::SurfaceKind, bool shows_cursor);
using OnDisplayDenied = void (*)(GC::Cell* selection, ScreenCapture::DisplayCaptureDenial);
using OnDisplayCaptureStarted = void (*)(GC::Cell* opening, DisplayCaptureVideoSource*);
using OnDisplayCaptureFailed = void (*)(GC::Cell* opening, DisplayCaptureVideoSource::StartFailure);

extern "C" {
// Defined in Bindings/Rust/src/media_capture/media_devices.rs.
HTML::Window* web_rust_media_devices_window(MediaDevices const*);
void web_rust_media_devices_camera_list_changed(MediaDevices*);
void web_rust_media_devices_end_tracks_without_permission(MediaDevices*);
void web_rust_media_devices_track_was_cloned(MediaDevices*, MediaStreamTrack* clone);
void web_rust_media_devices_track_source_ended(MediaDevices*, MediaStreamTrack*);
void web_rust_media_devices_system_focus_changed(MediaDevices*);
bool web_rust_media_devices_is_capturing(MediaDevices const*);
void web_rust_media_devices_stop_all_sources(MediaDevices*);

// Called by Bindings/Rust/src/media_capture/media_devices.rs.
u64 web_media_devices_add_camera_list_listener(MediaDevices*);
void web_media_devices_remove_camera_list_listener(u64 listener_id);
void web_media_devices_ensure_watching_cameras();
bool web_media_devices_has_camera_list();
bool web_media_devices_request_fresh_camera_list();
void web_media_devices_for_each_camera(void* devices, OnDevice);
void web_media_devices_request_device_id_salt(HTML::Window*, void* salt, void (*on_salt)(void*, ReadonlySpan<u8>));
void web_media_devices_tie_track(TrackMedia*, MediaDevices*, CaptureDeviceKind, FlatPtr platform_device_id);
MediaDevices* web_media_devices_of_track(TrackMedia const*);
CaptureDeviceKind web_media_devices_capture_device_kind(TrackMedia const*);
FlatPtr web_media_devices_platform_device_id(TrackMedia const*);
void web_media_devices_open_camera(HTML::Window*, FlatPtr platform_device_id, Camera::StreamRequest const*, GC::Cell* opening, OnCameraOpened);
void web_media_devices_set_camera_source(TrackMedia*, CameraVideoSource*);
void web_media_devices_request_display_capture(HTML::Window*, DisplayMediaRequest const*, GC::Cell* selection, OnDisplayGranted, OnDisplayDenied);
FlatPtr web_media_devices_start_display_capture(HTML::Window*, u64 session_id, ScreenCapture::SurfaceKind, DisplayMediaRequest const*, TrackMedia*, GC::Cell* opening, OnDisplayCaptureStarted, OnDisplayCaptureFailed);
void web_media_devices_apply_display_capture_settings(DisplayCaptureVideoSource const*, MediaStreamTrack*);
void web_media_devices_did_fail_to_start_display_capture(HTML::Window*, u64 session_id);
}

HTML::Window& MediaDevices::window() const
{
    return *web_rust_media_devices_window(this);
}

void MediaDevices::end_tracks_without_permission()
{
    web_rust_media_devices_end_tracks_without_permission(this);
}

void MediaDevices::track_was_cloned(MediaStreamTrack& clone)
{
    web_rust_media_devices_track_was_cloned(this, &clone);
}

void MediaDevices::track_source_ended(MediaStreamTrack& track)
{
    web_rust_media_devices_track_source_ended(this, &track);
}

void MediaDevices::system_focus_changed()
{
    web_rust_media_devices_system_focus_changed(this);
}

bool MediaDevices::is_capturing() const
{
    return web_rust_media_devices_is_capturing(this);
}

void MediaDevices::stop_all_sources()
{
    web_rust_media_devices_stop_all_sources(this);
}

u64 web_media_devices_add_camera_list_listener(MediaDevices* media_devices)
{
    return Camera::Devices::the().add_devices_changed_listener([weak_media_devices = GC::Weak { *media_devices }] {
        if (auto media_devices = weak_media_devices.ptr())
            web_rust_media_devices_camera_list_changed(media_devices.ptr());
    });
}

void web_media_devices_remove_camera_list_listener(u64 listener_id)
{
    Camera::Devices::the().remove_devices_changed_listener(listener_id);
}

void web_media_devices_ensure_watching_cameras()
{
    Camera::Devices::the().ensure_watching();
}

bool web_media_devices_has_camera_list()
{
    return Camera::Devices::the().has_device_list();
}

bool web_media_devices_request_fresh_camera_list()
{
    return Camera::Devices::the().request_fresh_device_list();
}

void web_media_devices_for_each_camera(void* devices, OnDevice on_device)
{
    for (auto const& camera : Camera::Devices::the().devices()) {
        on_device(devices, {
                               .dom_device_id = Utf16String::from_utf8_with_replacement_character(camera.dom_device_id.view()).into_raw(),
                               .label = Utf16String::from_utf8_with_replacement_character(camera.label.view()).into_raw(),
                               .group_id = Utf16String::from_utf8_with_replacement_character(camera.group_id.view()).into_raw(),
                               .is_default = camera.is_default,
                           });
    }
}

void web_media_devices_request_device_id_salt(HTML::Window* window, void* salt, void (*on_salt)(void*, ReadonlySpan<u8>))
{
    auto bytes = window->page().client().page_did_request_media_device_salt(HTML::relevant_settings_object(*window).id());
    on_salt(salt, bytes.bytes());
}

void web_media_devices_tie_track(TrackMedia* track_media, MediaDevices* media_devices, CaptureDeviceKind kind, FlatPtr platform_device_id)
{
    Optional<Utf16String> device_id;
    if (platform_device_id != 0)
        device_id = Utf16String::adopt_raw(platform_device_id);
    track_media->set_media_devices(*media_devices, kind, move(device_id));
}

MediaDevices* web_media_devices_of_track(TrackMedia const* track_media)
{
    return track_media->media_devices().ptr();
}

CaptureDeviceKind web_media_devices_capture_device_kind(TrackMedia const* track_media)
{
    return track_media->capture_device_kind().value();
}

FlatPtr web_media_devices_platform_device_id(TrackMedia const* track_media)
{
    if (auto device_id = track_media->device_id(); device_id.has_value())
        return device_id.release_value().into_raw();
    return 0;
}

static DeviceAccess device_access(ErrorOr<void> const& access)
{
    if (!access.is_error())
        return DeviceAccess::Granted;
    if (access.error().is_errno() && access.error().code() == EPERM)
        return DeviceAccess::NotPermitted;
    if (access.error().is_errno() && access.error().code() == EIO)
        return DeviceAccess::NotReadable;
    return DeviceAccess::Failed;
}

void web_media_devices_open_camera(HTML::Window* window, FlatPtr platform_device_id, Camera::StreamRequest const* request, GC::Cell* opening, OnCameraOpened on_opened)
{
    auto device_id = Utf16String::from_raw(platform_device_id).to_byte_string();
    Camera::StreamRequest stream_request {
        .width = min(request->width, Camera::MAXIMUM_PICTURE_DIMENSION),
        .height = min(request->height, Camera::MAXIMUM_PICTURE_DIMENSION),
        .frame_rate = request->frame_rate,
    };
    auto source = CameraVideoSource::create();
    source->open(window->page(), device_id, stream_request,
        [opening = GC::Root<GC::Cell>(*opening), source, on_opened](ErrorOr<void> access) {
            Camera::StreamRequest settings {
                .width = source->width(),
                .height = source->height(),
                .frame_rate = source->frame_rate(),
            };
            on_opened(opening.ptr(), device_access(access), source.ptr(), settings);
        });
}

void web_media_devices_set_camera_source(TrackMedia* track_media, CameraVideoSource* source)
{
    track_media->set_video_picture_source(*source);
}

static ScreenCapture::StreamConfiguration stream_configuration(DisplayMediaRequest const& request)
{
    ScreenCapture::StreamConfiguration configuration;
    if (request.max_width != 0)
        configuration.max_width = request.max_width;
    if (request.max_height != 0)
        configuration.max_height = request.max_height;
    if (request.max_frame_rate != 0)
        configuration.max_frame_rate = request.max_frame_rate;
    configuration.show_cursor = request.shows_cursor;
    return configuration;
}

void web_media_devices_request_display_capture(HTML::Window* window, DisplayMediaRequest const* request, GC::Cell* selection, OnDisplayGranted on_granted, OnDisplayDenied on_denied)
{
    window->page().request_display_capture(window->associated_document().id(), { .offer_monitors = request->offers_monitors, .offer_windows = true }, request->shows_cursor,
        GC::create_function(GC::Heap::the(), GC::captures(GC::Ref { *selection }, on_granted, on_denied), [](auto& selection, auto& on_granted, auto& on_denied, Page::DisplayCaptureOutcome outcome) {
            outcome.visit(
                [&](ScreenCapture::DisplayCaptureDenial denial) {
                    on_denied(selection.ptr(), denial);
                },
                [&](ScreenCapture::DisplayCaptureGrant const& grant) {
                    on_granted(selection.ptr(), grant.session_id, grant.kind, grant.shows_cursor);
                });
        }));
}

// Returns the message of the error for a configuration that the server would not take, or 0.
FlatPtr web_media_devices_start_display_capture(HTML::Window* window, u64 session_id, ScreenCapture::SurfaceKind surface, DisplayMediaRequest const* request, TrackMedia* track_media, GC::Cell* opening, OnDisplayCaptureStarted on_started, OnDisplayCaptureFailed on_failed)
{
    auto source = DisplayCaptureVideoSource::create(*window, session_id, surface, stream_configuration(*request),
        [opening = GC::Root<GC::Cell>(*opening), on_started, on_failed](DisplayCaptureVideoSource& source, ErrorOr<void, DisplayCaptureVideoSource::StartFailure> started) {
            if (started.is_error())
                on_failed(opening.ptr(), started.error());
            else
                on_started(opening.ptr(), &source);
        });
    if (source.is_error())
        return Utf16String::formatted("{}", source.error()).into_raw();
    track_media->set_video_picture_source(source.release_value());
    return 0;
}

void web_media_devices_apply_display_capture_settings(DisplayCaptureVideoSource const* source, MediaStreamTrack* track)
{
    source->apply_settings_to(*track);
}

void web_media_devices_did_fail_to_start_display_capture(HTML::Window* window, u64 session_id)
{
    window->page().client().page_did_fail_to_start_display_capture(session_id);
}

}
