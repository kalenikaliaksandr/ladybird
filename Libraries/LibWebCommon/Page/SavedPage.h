/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

#pragma once

#include <AK/Array.h>
#include <AK/Optional.h>
#include <AK/String.h>
#include <AK/Types.h>
#include <AK/Utf16String.h>
#include <AK/Vector.h>
#include <LibHTTP/Header.h>
#include <LibIPC/File.h>
#include <LibIPC/Forward.h>
#include <LibIPC/TransportHandle.h>
#include <LibURL/URL.h>
#include <LibWebCommon/HTML/CrossProcessId.h>
#include <LibWebCommon/HTML/DocumentRestrictions.h>
#include <LibWebCommon/HTML/SerializationRecords.h>

namespace Web {

// The key that the file of a page is sealed with. The Hub makes one for each file.
using SavedPageKey = Array<u8, 32>;

// What the front of the file says of the build that wrote it, which can be read without the key.
struct SavedPageBuild {
    String release;
    String commit;
    // In seconds since the Unix epoch.
    u64 committed_at { 0 };
};

enum class AfterSavingPage : u8 {
    // The page runs nothing until the Hub closes it, or lets it go on.
    StayFrozen,
    GoOn,
};

struct OpenBroadcastChannel {
    String storage_key;
    Utf16String name;

    bool operator==(OpenBroadcastChannel const&) const = default;
};

// What a page would hear of from others of its site while it is in a file. The Hub keeps that until the page is back.
struct EventsThatPageListensTo {
    bool storage_events { false };
    bool cookie_changes { false };
    // The channels that it has open, whether or not it has a listener yet.
    Vector<OpenBroadcastChannel> broadcast_channels;
    // NB: The Hub can't keep anything for a worker, so a page whose worker missed a message is loaded again.
    Vector<OpenBroadcastChannel> broadcast_channels_of_workers;
};

// A MessagePort of a page that is away, whose other end is not in the page's file, as that of a shared worker that goes
// on without the page.
struct OutsidePort {
    // What the file calls it.
    u64 number { 0 };
    // What it has in common with the port at the other end only, or 0 if that one is gone.
    u64 link { 0 };
    // What waits for the port and is not in the file, each message as it goes over a transport.
    Vector<HTML::TransferDataEncoder> messages;
    // Empty if the other end is gone.
    Optional<IPC::TransportHandle> transport;
};

// What a shared worker that was saved says about itself, besides what is in its file.
struct SavedWorkerEnvironment {
    URL::URL url;
    // The response that the policies of the worker follow from.
    u16 response_status { 0 };
    Vector<HTTP::Header> response_headers {};
    // In milliseconds since the Unix epoch.
    double time_origin { 0 };
};

struct WorkerSavingResult {
    bool is_saved { false };
    String report;
    Optional<SavedWorkerEnvironment> environment {};
    // Its own, and those of its dedicated workers.
    Vector<OpenBroadcastChannel> broadcast_channels {};
    // As for a page.
    Vector<OutsidePort> outside_ports {};
};

struct SavedWorkerToLoad {
    IPC::File file;
    SavedPageKey key;
    SavedWorkerEnvironment environment;
    // The worker gets these once it is loaded.
    Vector<u64> numbers_of_outside_ports {};
};

struct PageSavingResult {
    bool is_saved { false };
    // Whether the page was only in the middle of something, so that another try a while later may save it.
    bool may_be_saved_later { false };
    // Why the page can't be saved, or what it loses, one to a line.
    String report;
    // How long the page stood still, up to the moment when it could have gone on.
    double pause_in_milliseconds { 0 };
    // The page has nothing of these until it gets them back, so it can't go on without them.
    Vector<OutsidePort> outside_ports {};
};

// A frame that would come back with other rights if only its attributes gave it any, by the number of its window in the file.
struct RestrictedFrame {
    u32 window_number { 0 };
    HTML::CrossProcessId navigable_id;
    HTML::CrossProcessId document_id;
};

struct RestrictedFrameToLoad {
    u32 window_number { 0 };
    HTML::DocumentRestrictions restrictions;
};

// The file that a navigation takes its document from.
struct SavedPageToLoad {
    IPC::File file;
    SavedPageKey key;
    // What the document is at. Script may have changed it since the document was created.
    URL::URL url;
    // What the documents of the page had last heard about the tab.
    bool was_visible { false };
    bool had_system_focus { false };
    // Whether the page has what the user typed. Its databases and shared workers can be gone by now, and it finds them closed
    // then instead of being refused.
    bool goes_on_without_what_is_gone { false };
    Vector<RestrictedFrameToLoad> restricted_frames {};
    Vector<OutsidePort> outside_ports {};
};

}

#include <LibWebCommon/Page/SavedPageCodecs.h>
