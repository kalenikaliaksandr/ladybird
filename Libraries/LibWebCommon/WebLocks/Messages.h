/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

#pragma once

#include <AK/Utf16String.h>
#include <AK/Vector.h>
#include <LibWebCommon/HTML/Scripting/EnvironmentId.h>

namespace Web::WebLocks {

enum class Operation : u8 {
    Request,
    Abort,
    Release,
    Query,
    TerminateWorker,
};

struct Command {
    HTML::EnvironmentId environment_id;
    Operation operation;
    u64 id;
    Utf16String name {};
    bool shared { false };
    bool if_available { false };
    bool steal { false };
};

enum class Outcome : u8 {
    Granted,
    Unavailable,
    Stolen,
    Released,
    Snapshot,
    Refused,
};

struct LockInfo {
    Utf16String name;
    HTML::EnvironmentId client_id;
    bool shared;
    bool held;
};

struct Notice {
    u64 id;
    Outcome outcome;
    Vector<LockInfo> locks {};
};

}

#include <LibWebCommon/WebLocks/MessagesCodecs.h>
