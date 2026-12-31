/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

#pragma once

#include <AK/Optional.h>
#include <AK/Utf16String.h>
#include <AK/Vector.h>
#include <LibURL/URL.h>
#include <LibWebCommon/HTML/CrossProcessId.h>
#include <LibWebCommon/HTML/DocumentRestrictions.h>

namespace Web::HTML {

struct NavigableOfPage {
    CrossProcessId id;
    URL::URL active_document_url;
    bool is_navigating { false };
    bool active_document_was_requested_by_post { false };
    // Of the active session history entry. Empty if the active document is in another process than the one that asks.
    Utf16String navigation_api_id;
    // Of a frame whose document the asking process has.
    Optional<DocumentRestrictions> restrictions_of_active_document {};
};

// What the browser process knows of the navigations of a page after everything that the process asking for it asked for
// before.
struct NavigationsOfPage {
    bool has_pending_history_steps { false };
    Vector<NavigableOfPage> navigables;
};

}

#include <LibWebCommon/HTML/NavigationsOfPageCodecs.h>
