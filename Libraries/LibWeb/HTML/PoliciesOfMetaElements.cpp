/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

#include <AK/Utf16String.h>
#include <LibURL/Origin.h>
#include <LibWeb/DOM/Document.h>
#include <LibWeb/HTML/PoliciesOfMetaElements.h>
#include <LibWebCommon/ContentSecurityPolicy/Directives/Names.h>
#include <LibWebCommon/ContentSecurityPolicy/Policy.h>
#include <LibWebCommon/HTML/PolicyContainers.h>
#include <LibWebCommon/ReferrerPolicy/ReferrerPolicy.h>

namespace Web::HTML {

extern "C" {
void rust_dom_for_each_policy_of_meta_elements(DOM::Document const&, void* context, void (*callback)(void* context, bool is_referrer_policy, FlatPtr content));
}

void set_referrer_policy_from_meta_content(PolicyContainer& policy_container, Utf16String const& content)
{
    // 4. Let value be the value of element's content attribute, converted to ASCII lowercase.
    auto value = content.utf16_view();

    // 5. If value is one of the values given in the first column of the following table, then set value to the value given in the second column:
    // 6. If value is a referrer policy, then set element's node document's policy container's referrer policy to policy.
    if (value.equals_ignoring_ascii_case(u"never"sv))
        policy_container.referrer_policy = ReferrerPolicy::ReferrerPolicy::NoReferrer;
    else if (value.equals_ignoring_ascii_case(u"default"sv))
        policy_container.referrer_policy = ReferrerPolicy::DEFAULT_REFERRER_POLICY;
    else if (value.equals_ignoring_ascii_case(u"always"sv))
        policy_container.referrer_policy = ReferrerPolicy::ReferrerPolicy::UnsafeURL;
    else if (value.equals_ignoring_ascii_case(u"origin-when-crossorigin"sv))
        policy_container.referrer_policy = ReferrerPolicy::ReferrerPolicy::OriginWhenCrossOrigin;
    else if (auto policy = ReferrerPolicy::from_string(value); policy.has_value())
        policy_container.referrer_policy = *policy;
}

void enforce_meta_content_security_policy(PolicyContainer& policy_container, URL::Origin const& document_origin, Utf16String const& content)
{
    // 3. Let policy be the result of executing Content Security Policy's parse a serialized Content Security Policy
    //    algorithm on the meta element's content attribute's value, with a source of "meta", and a disposition of
    //    "enforce".
    auto policy = ContentSecurityPolicy::Policy::parse_a_serialized_csp(content, ContentSecurityPolicy::Policy::Source::Meta, ContentSecurityPolicy::Policy::Disposition::Enforce);

    // 4. Remove all occurrences of the report-uri, frame-ancestors, and sandbox directives from policy.
    policy->remove_directive(ContentSecurityPolicy::Directives::Names::ReportUri);
    policy->remove_directive(ContentSecurityPolicy::Directives::Names::FrameAncestors);
    policy->remove_directive(ContentSecurityPolicy::Directives::Names::Sandbox);

    // FIXME: File spec issue stating the policy's self origin isn't set here.
    policy->set_self_origin(document_origin);

    // 5. Enforce the policy policy.
    policy_container.csp_list.enforce_policy(policy);
}

void apply_policies_of_meta_elements(PolicyContainer& policy_container, DOM::Document const& document)
{
    struct Context {
        PolicyContainer& policy_container;
        URL::Origin document_origin;
    } context { policy_container, document.origin() };
    rust_dom_for_each_policy_of_meta_elements(document, &context, [](void* raw_context, bool is_referrer_policy, FlatPtr raw_content) {
        auto& context = *static_cast<Context*>(raw_context);
        auto content = Utf16String::from_raw(raw_content);
        if (is_referrer_policy)
            set_referrer_policy_from_meta_content(context.policy_container, content);
        else
            enforce_meta_content_security_policy(context.policy_container, context.document_origin, content);
    });
}

}
