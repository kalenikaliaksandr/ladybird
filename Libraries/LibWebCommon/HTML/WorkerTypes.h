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

// Whether a SharedWorker is one of a saved page that is loaded, and where its worker is.
// NB: Rust has these values as well, in Bindings/Rust/src/snapshot/workers.rs.
enum class SharedWorkerOfSavedPage : u8 {
    No = 0,
    // The worker goes on from the state that the page has, and no other worker may have taken its place.
    BringsState = 1,
    // The same, for another SharedWorker of the page.
    JoinsOtherOfPage = 2,
    // The worker went on for its other owners, and the page has the port that connects it already.
    WentOnWithoutPage = 3,
};

using RequestCredentials = Bindings::RequestCredentials;

using WorkerType = Bindings::WorkerType;

}
