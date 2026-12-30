/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

#pragma once

#include <AK/Types.h>
#include <LibWeb/Export.h>

namespace Web::WebLocks {

struct Notice;
WEB_API void deliver_notice(Notice);

}
