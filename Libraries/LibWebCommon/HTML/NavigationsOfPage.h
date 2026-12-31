/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

#pragma once

#include <AK/Vector.h>
#include <LibURL/URL.h>
#include <LibWebCommon/HTML/CrossProcessId.h>

namespace Web::HTML {

struct NavigableOfPage {
    CrossProcessId id;
    URL::URL active_document_url;
    bool is_navigating { false };
    bool active_document_was_requested_by_post { false };
};

// What the browser process knows of the navigations of a page after everything that the process asking for it asked for
// before.
struct NavigationsOfPage {
    bool has_pending_history_steps { false };
    Vector<NavigableOfPage> navigables;
};

}

#include <LibWebCommon/HTML/NavigationsOfPageCodecs.h>
