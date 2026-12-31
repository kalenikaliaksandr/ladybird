/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

#pragma once

#include <AK/Array.h>
#include <AK/String.h>
#include <AK/Types.h>
#include <AK/Utf16String.h>
#include <AK/Vector.h>
#include <LibIPC/File.h>
#include <LibIPC/Forward.h>
#include <LibWebCommon/HTML/CrossProcessId.h>
#include <LibWebCommon/HTML/DocumentRestrictions.h>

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

// What a page would hear of from others of its site while it is in a file. The Hub keeps that until the page is back.
struct EventsThatPageListensTo {
    struct BroadcastChannel {
        String storage_key;
        Utf16String name;

        bool operator==(BroadcastChannel const&) const = default;
    };

    bool storage_events { false };
    bool cookie_changes { false };
    // The channels that it has open, whether or not it has a listener yet.
    Vector<BroadcastChannel> broadcast_channels;
};

struct PageSavingResult {
    bool is_saved { false };
    // Whether the page was only in the middle of something, so that another try a while later may save it.
    bool may_be_saved_later { false };
    // Why the page can't be saved, or what it loses, one to a line.
    String report;
    // How long the page stood still, up to the moment when it could have gone on.
    double pause_in_milliseconds { 0 };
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
    Vector<RestrictedFrameToLoad> restricted_frames {};
};

}

#include <LibWebCommon/Page/SavedPageCodecs.h>
