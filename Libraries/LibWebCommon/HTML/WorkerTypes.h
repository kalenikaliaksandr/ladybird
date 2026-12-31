/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

#pragma once

#include <AK/Types.h>
#include <LibWebCommon/Bindings/Request.h>
#include <LibWebCommon/Bindings/Worker.h>

namespace Web::HTML {

enum class AgentType : u8 {
    SimilarOriginWindow,
    DedicatedWorker,
    SharedWorker,
    ServiceWorker,
    Worklet,
};

// Whether a SharedWorker is one of a saved page that is loaded. Its worker goes on from its saved state then, which the first
// of them brings along, and no other worker may have taken its place.
enum class SharedWorkerOfSavedPage : u8 {
    No,
    BringsState,
    JoinsOtherOfPage,
};

using RequestCredentials = Bindings::RequestCredentials;

using WorkerType = Bindings::WorkerType;

}
