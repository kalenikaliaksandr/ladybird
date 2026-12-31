/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

#pragma once

#include <LibGC/CaptureTraits.h>
#include <LibIPC/Reply.h>

// A GC::Function may keep the reply that it owes until it runs.
template<typename... Values>
struct GC::IsUntracedCapture<IPC::Reply<Values...>> : TrueType { };
