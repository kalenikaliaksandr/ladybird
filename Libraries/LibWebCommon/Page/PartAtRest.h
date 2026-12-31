/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

#pragma once

#include <AK/String.h>
#include <AK/Types.h>
#include <AK/Vector.h>
#include <LibIPC/Forward.h>

namespace Web {

// A MessagePort that is entangled with one of another process. The Hub hears nothing of what is sent over it.
struct PortToOtherProcess {
    // Tells the port from the others of its process.
    u64 number { 0 };
    // How many messages this end has sent and received.
    u64 messages { 0 };
};

// What a process says of the documents that it has of a tab, after they stood still for a while.
struct PartAtRest {
    // The messages of the Hub that came since then and may have changed the documents, by name.
    Vector<String> came;
    // How many messages the documents have ever posted to windows of other processes, and have got from there.
    u64 messages_posted { 0 };
    u64 messages_delivered { 0 };
    Vector<PortToOtherProcess> ports;
};

}

#include <LibWebCommon/Page/PartAtRestCodecs.h>
