/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

#pragma once

#include <AK/Forward.h>
#include <LibURL/Forward.h>
#include <LibWeb/Forward.h>

namespace Web::HTML {

// Steps 4 to 6 of https://html.spec.whatwg.org/multipage/semantics.html#meta-referrer
void set_referrer_policy_from_meta_content(PolicyContainer&, Utf16String const& content);

// Steps 3 to 5 of https://html.spec.whatwg.org/multipage/semantics.html#attr-meta-http-equiv-content-security-policy
void enforce_meta_content_security_policy(PolicyContainer&, URL::Origin const& document_origin, Utf16String const& content);

// Does both for the meta elements that are in the document now, in tree order. They are what a page brings along when it is loaded from a file.
void apply_policies_of_meta_elements(PolicyContainer&, DOM::Document const&);

}
