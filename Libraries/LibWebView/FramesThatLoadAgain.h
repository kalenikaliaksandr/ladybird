/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

#pragma once

#include <AK/Function.h>
#include <AK/String.h>
#include <AK/Vector.h>
#include <LibWebView/Forward.h>
#include <LibWebView/ReasonNotToSave.h>

namespace WebView {

// The file of a page has nothing of the documents that other processes have for its frames. They load again as the page
// comes back, and may be others then, as after a reload of the tab. So the page can only be saved if nobody would miss what
// they were: neither the user, nor a document that they exchanged messages with.

// Why the frames can't load again, as far as the browser knows.
Vector<ReasonNotToSave> what_keeps_frames_from_loading_again(CanonicalTraversable const&);

// Asks the processes of the frames for what the user left in them that the browser does not hear of. Once all have
// answered, this says why the frames can't load again, or nothing. It never does if one of the processes hangs.
void ask_what_keeps_frames_from_loading_again(CanonicalTraversable const&, Function<void(String reasons)> on_done);

}
