/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

#pragma once

#include <AK/Vector.h>
#include <LibURL/Origin.h>
#include <LibURL/URL.h>
#include <LibWebCommon/HTML/CrossOrigin/OpenerPolicy.h>
#include <LibWebCommon/HTML/CrossProcessId.h>
#include <LibWebCommon/HTML/SandboxingFlagSet.h>
#include <LibWebCommon/HTML/SerializedPolicyContainer.h>
#include <LibWebCommon/PermissionsPolicy/PermissionsPolicy.h>

namespace Web::HTML {

// The URL and the rights that a document was created with, and whom it knows to be around it, as the browser process has
// them.
struct DocumentRestrictions {
    CrossProcessId document_id;
    URL::URL creation_url;
    URL::Origin origin;
    Vector<URL::Origin> ancestor_origins;
    SandboxingFlagSet sandboxing_flags {};
    PermissionsPolicy::PermissionsPolicy permissions_policy;
    // NB: This has no integrity policies.
    SerializedPolicyContainer policy_container;
    OpenerPolicy opener_policy;
};

}

#include <LibWebCommon/HTML/DocumentRestrictionsCodecs.h>
