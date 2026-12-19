/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

#pragma once

#include <AK/Forward.h>
#include <LibGC/Forward.h>

namespace WebContent {

// What this process knows about its memory, for a snapshot of the stats log: the census of the main thread's heap, the
// address range of the GC heap region, the style and layout memory reports of each document, and cache counters.
void add_memory_snapshot(GC::Heap&, JsonObject&);

}
