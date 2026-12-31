/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

#pragma once

#include <AK/Function.h>
#include <AK/Time.h>
#include <LibWeb/Export.h>
#include <LibWeb/Forward.h>
#include <LibWebCommon/Page/PartAtRest.h>

namespace Web {

// Has the documents that the page has in this process stand still once they have nothing to do, until
// let_part_go_on(). They hear freeze before. Says what they are busy with if they are so for longer than the limit, and
// then they don't stand still. It says so in the same turn of the event loop in which they come to rest.
WEB_API void bring_part_to_rest(Page&, AK::Duration limit, Function<void(String what_keeps_it_busy)> on_done);

// The documents hear resume only if they will not be asked to stand still again.
WEB_API void let_part_go_on(Page&, bool will_be_asked_again);

WEB_API Vector<PortToOtherProcess> ports_to_other_processes();

}
