/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

#include <AK/StringBuilder.h>
#include <LibFetch/Fetch/Infrastructure/HTTP/Requests.h>
#include <LibHTTP/HeaderList.h>
#include <LibWeb/DOM/Document.h>
#include <LibWeb/Fetch/Infrastructure/HTTP/ResponseView.h>
#include <LibWeb/HTML/BrowsingContext.h>
#include <LibWeb/HTML/HTMLIFrameElement.h>
#include <LibWeb/HTML/HTMLIFrameElementInlines.h>
#include <LibWeb/HTML/LocalTraversableNavigable.h>
#include <LibWeb/HTML/NavigableContainer.h>
#include <LibWeb/HTML/NavigableContainerInlines.h>
#include <LibWeb/HTML/PoliciesOfMetaElements.h>
#include <LibWeb/HTML/PolicyContainerFromFetchResponse.h>
#include <LibWeb/HTML/Scripting/Environments.h>
#include <LibWeb/HTML/Window.h>
#include <LibWebCommon/HTML/CrossOrigin/OpenerPolicy.h>
#include <LibWebCommon/HTML/CrossOriginIsolationMode.h>
#include <LibWebCommon/HTML/DocumentRestrictions.h>
#include <LibWebCommon/HTML/PolicyContainers.h>
#include <LibWebCommon/HTML/SandboxingFlagSet.h>
#include <LibWebCommon/PermissionsPolicy/PermissionsPolicy.h>

namespace Web::DOM {

namespace {

// What a document may not do, or who may do something with it, as texts that a page snapshot can keep and compare.
class Restrictions {
public:
    struct Restriction {
        ReadonlyBytes name;
        ReadonlySpan<ReadonlyBytes> values;
    };
    using Callback = void (*)(void* context, Restriction);

    Restrictions(void* context, Callback callback)
        : m_context(context)
        , m_callback(callback)
    {
    }

    void add(StringView name, Vector<String> const& values)
    {
        Vector<ReadonlyBytes> lent_values;
        for (auto const& value : values)
            lent_values.append(value.bytes());
        m_callback(m_context, { name.bytes(), lent_values.span() });
    }

    void add_sandboxing_flags(StringView name, HTML::SandboxingFlagSet flags)
    {
        using enum HTML::SandboxingFlagSet;
        static constexpr struct {
            HTML::SandboxingFlagSet flag;
            StringView name;
        } names[] = {
            { SandboxedNavigation, "navigation"sv },
            { SandboxedAuxiliaryNavigation, "auxiliary navigation"sv },
            { SandboxedTopLevelNavigationWithoutUserActivation, "top-level navigation without user activation"sv },
            { SandboxedTopLevelNavigationWithUserActivation, "top-level navigation with user activation"sv },
            { SandboxedPlugins, "plugins"sv },
            { SandboxedOrigin, "origin"sv },
            { SandboxedForms, "forms"sv },
            { SandboxedPointerLock, "pointer lock"sv },
            { SandboxedScripts, "scripts"sv },
            { SandboxedAutomaticFeatures, "automatic features"sv },
            { SandboxedDocumentDomain, "document.domain"sv },
            { SandboxPropagatesToAuxiliaryBrowsingContexts, "propagates to auxiliary browsing contexts"sv },
            { SandboxedModals, "modals"sv },
            { SandboxedOrientationLock, "orientation lock"sv },
            { SandboxedPresentation, "presentation"sv },
            { SandboxedDownloads, "downloads"sv },
            { SandboxedCustomProtocols, "custom protocols"sv },
        };
        Vector<String> values;
        for (auto const& entry : names) {
            if (has_flag(flags, entry.flag))
                values.append(MUST(String::from_utf8(entry.name)));
            flags &= ~entry.flag;
        }
        VERIFY(to_underlying(flags) == 0);
        add(name, values);
    }

    void add_policy_container(HTML::PolicyContainer const& policy_container)
    {
        Vector<String> policies;
        for (auto const& policy : policy_container.csp_list.policies()) {
            StringBuilder directives;
            for (auto const& directive : policy->serialize().directives) {
                directives.append(directive.name.view());
                for (auto const& value : directive.value)
                    directives.appendff(" {}", value);
                directives.append("; "sv);
            }
            policies.append(policy->disposition() == ContentSecurityPolicy::Policy::Disposition::Enforce ? "enforce"_string : "report"_string);
            policies.append(policy->source() == ContentSecurityPolicy::PolicySource::Header ? "header"_string : "meta"_string);
            policies.append(policy->self_origin().serialize());
            policies.append(MUST(directives.to_string()));
            policies.append(policy->pre_parsed_policy_string());
        }
        add("content security policies"sv, policies);

        auto const& embedder_policy = policy_container.embedder_policy;
        add("embedder policy"sv,
            { embedder_policy_value(embedder_policy.value),
                MUST(String::formatted("{}", embedder_policy.reporting_endpoint)),
                embedder_policy_value(embedder_policy.report_only_value),
                MUST(String::formatted("{}", embedder_policy.report_only_reporting_endpoint)) });
        add("referrer policy"sv, { MUST(String::from_utf8(ReferrerPolicy::to_string(policy_container.referrer_policy))) });
        add_integrity_policy("integrity policy"sv, policy_container.integrity_policy);
        add_integrity_policy("report-only integrity policy"sv, policy_container.report_only_integrity_policy);
        add("force-load-at-top"sv, { yes_or_no(policy_container.force_load_at_top) });

        Vector<String> insecure_requests { yes_or_no(policy_container.insecure_requests_policy() == UpgradeInsecureRequests::InsecureRequestsPolicy::Upgrade) };
        for (auto const& tuple : policy_container.upgrade_insecure_navigations_set().tuples())
            insecure_requests.append(tuple.port.has_value() ? MUST(String::formatted("{}:{}", tuple.host.serialize(), *tuple.port)) : tuple.host.serialize());
        add("upgrade of insecure requests"sv, insecure_requests);
    }

    void add_permissions_policy(PermissionsPolicy::PermissionsPolicy const& policy)
    {
        Vector<String> values;
        for (size_t i = 0; i < PermissionsPolicy::supported_feature_count; ++i) {
            auto feature = static_cast<PermissionsPolicy::PolicyControlledFeature>(i);
            StringBuilder value;
            value.appendff("{}: {}", PermissionsPolicy::policy_controlled_feature_token(feature),
                policy.inherited_policy_for_a_feature(feature) == PermissionsPolicy::FeatureValue::Enabled ? "enabled"sv : "disabled"sv);
            if (auto allowlist = policy.declared_policy.declarations.get(feature); allowlist.has_value()) {
                value.append(", declared for"sv);
                if (allowlist->is_the_special_value_star)
                    value.append(" *"sv);
                if (allowlist->self_origin.has_value())
                    value.appendff(" self={}", allowlist->self_origin->serialize());
                if (allowlist->src_origin.has_value())
                    value.appendff(" src={}", allowlist->src_origin->serialize());
                for (auto const& expression : allowlist->expressions)
                    value.appendff(" {}", expression);
            }
            values.append(MUST(value.to_string()));
        }
        add("permissions policy"sv, values);
    }

    void add_opener_policy(HTML::OpenerPolicy const& policy)
    {
        auto endpoint = [](Optional<Utf16String> const& endpoint) { return endpoint.has_value() ? MUST(String::formatted("\"{}\"", *endpoint)) : String {}; };
        add("opener policy"sv,
            { opener_policy_value(policy.value), endpoint(policy.reporting_endpoint), opener_policy_value(policy.report_only_value), endpoint(policy.report_only_reporting_endpoint) });
    }

    void add_origin(URL::Origin const& origin)
    {
        auto domain = origin.is_opaque() ? Optional<URL::Host> {} : origin.domain();
        add("origin"sv, { origin.serialize(), domain.has_value() ? domain->serialize() : String {} });
    }

    // NB: A document can hide itself behind an opaque origin from those that it contains.
    void add_ancestor_origins(ReadonlySpan<URL::Origin> origins)
    {
        Vector<String> values;
        for (auto const& origin : origins)
            values.append(origin.serialize());
        add("ancestor origins"sv, values);
    }

    static String yes_or_no(bool value) { return value ? "yes"_string : "no"_string; }

private:
    static String embedder_policy_value(HTML::EmbedderPolicyValue value)
    {
        switch (value) {
        case HTML::EmbedderPolicyValue::UnsafeNone:
            return "unsafe-none"_string;
        case HTML::EmbedderPolicyValue::RequireCorp:
            return "require-corp"_string;
        case HTML::EmbedderPolicyValue::Credentialless:
            return "credentialless"_string;
        }
        VERIFY_NOT_REACHED();
    }

    static String opener_policy_value(HTML::OpenerPolicyValue value)
    {
        switch (value) {
        case HTML::OpenerPolicyValue::UnsafeNone:
            return "unsafe-none"_string;
        case HTML::OpenerPolicyValue::SameOriginAllowPopups:
            return "same-origin-allow-popups"_string;
        case HTML::OpenerPolicyValue::SameOrigin:
            return "same-origin"_string;
        case HTML::OpenerPolicyValue::SameOriginPlusCOEP:
            return "same-origin-plus-COEP"_string;
        case HTML::OpenerPolicyValue::NoopenerAllowPopups:
            return "noopener-allow-popups"_string;
        }
        VERIFY_NOT_REACHED();
    }

    void add_integrity_policy(StringView name, SRI::IntegrityPolicy const& policy)
    {
        StringBuilder destinations;
        for (auto destination : policy.blocked_destinations)
            destinations.appendff("{} ", Fetch::Infrastructure::request_destination_to_string(destination));
        auto list = [](Vector<Utf16String> const& texts) {
            StringBuilder builder;
            for (auto const& text : texts)
                builder.appendff("{} ", text);
            return MUST(builder.to_string());
        };
        add(name, { list(policy.sources), MUST(destinations.to_string()), list(policy.endpoints) });
    }

    void* m_context { nullptr };
    Callback m_callback { nullptr };
};

struct LentHeader {
    ReadonlyBytes name;
    ReadonlyBytes value;
};

}

extern "C" {
void web_page_snapshot_restrictions(Document&, void* context, Restrictions::Callback);
void web_page_snapshot_restrictions_in_the_browser_process(HTML::DocumentRestrictions const&, Document const&, void* context, Restrictions::Callback);
void web_page_snapshot_policies_of_loaded_page(Document&, u16 status, ReadonlySpan<LentHeader>, void* context, Restrictions::Callback);
void web_page_snapshot_restrictions_of_new_frame(Document& document_of_frame, Element const* container, Document& container_document, Document& document_of_page, u16 status, ReadonlySpan<LentHeader>, void* context, Restrictions::Callback);
}

// NB: Windows that a nested document opens have no opener if it has a policy and another origin than the page. That is all
//     it is asked for.
static bool opener_policy_says_something_of(Document const& document)
{
    auto navigable = document.navigable();
    if (!navigable)
        return false;
    if (!navigable->parent())
        return true;
    auto top_level_origin = document.relevant_settings_object().top_level_origin();
    return !top_level_origin.has_value() || !document.origin().is_same_origin(*top_level_origin);
}

// The names are those of the standards as far as they have one, as files keep them.
void web_page_snapshot_restrictions(Document& document, void* context, Restrictions::Callback callback)
{
    Restrictions restrictions { context, callback };
    restrictions.add_sandboxing_flags("sandboxing flags"sv, document.active_sandboxing_flag_set());
    restrictions.add_policy_container(*document.policy_container());
    restrictions.add_permissions_policy(document.permissions_policy());
    if (opener_policy_says_something_of(document))
        restrictions.add_opener_policy(document.opener_policy());

    // NB: A page cannot give itself these: they come from the browser process, or from the agent.
    auto const& settings = document.relevant_settings_object();
    auto browsing_context = document.browsing_context();
    restrictions.add_sandboxing_flags("sandboxing flags of popups"sv, browsing_context ? browsing_context->popup_sandboxing_flag_set() : HTML::SandboxingFlagSet {});
    restrictions.add_origin(document.origin());
    // NB: A document whose frame is gone tells nobody of its ancestors.
    if (browsing_context)
        restrictions.add_ancestor_origins(document.internal_ancestor_origin_objects_list().value_or({}));
    auto top_level_origin = settings.top_level_origin();
    restrictions.add("top-level origin"sv, { top_level_origin.has_value() ? top_level_origin->serialize() : String {} });
    restrictions.add("secure context"sv, { Restrictions::yes_or_no(HTML::is_secure_context(settings)) });
    restrictions.add("cross-origin isolation"sv,
        { Restrictions::yes_or_no(settings.agent_cluster_cross_origin_isolation_mode() != HTML::CrossOriginIsolationMode::None),
            Restrictions::yes_or_no(settings.cross_origin_isolated_capability() == HTML::CanUseCrossOriginIsolatedAPIs::Yes) });
}

static NonnullRefPtr<HTML::PolicyContainer> policy_container_of_response(Document& document_of_page, u16 status, ReadonlySpan<LentHeader> headers)
{
    auto header_list = HTTP::HeaderList::create();
    for (auto const& header : headers)
        header_list->append({ ByteString { header.name }, ByteString { header.value } });
    auto response = Fetch::Infrastructure::Response::create();
    response->set_url_list({ document_of_page.url() });
    response->set_status(status);
    response->set_header_list(move(header_list));
    return HTML::create_a_policy_container_from_a_fetch_response(Fetch::Infrastructure::ResponseView::create(response, nullptr), document_of_page.relevant_settings_object());
}

// What the page would have after loading: the policies of its response, which has the headers, and those of the meta elements that are in it now.
void web_page_snapshot_policies_of_loaded_page(Document& document, u16 status, ReadonlySpan<LentHeader> headers, void* context, Restrictions::Callback callback)
{
    auto policy_container = policy_container_of_response(document, status, headers);
    HTML::apply_policies_of_meta_elements(policy_container, document);
    Restrictions { context, callback }.add_policy_container(policy_container);
}

// What the browser process created the document with, and what the meta elements that are in the document now add to it.
void web_page_snapshot_restrictions_in_the_browser_process(HTML::DocumentRestrictions const& of_document, Document const& document, void* context, Restrictions::Callback callback)
{
    auto policy_container = HTML::create_a_policy_container_from_serialized_policy_container(of_document.policy_container);
    HTML::apply_policies_of_meta_elements(policy_container, document);

    Restrictions restrictions { context, callback };
    restrictions.add_sandboxing_flags("sandboxing flags"sv, of_document.sandboxing_flags);
    restrictions.add_policy_container(policy_container);
    restrictions.add_permissions_policy(of_document.permissions_policy);
    if (opener_policy_says_something_of(document))
        restrictions.add_opener_policy(of_document.opener_policy);
    restrictions.add_origin(of_document.origin);
    restrictions.add_ancestor_origins(of_document.ancestor_origins);
}

// What the document of a frame would have in the place of document_of_frame if it was made for a loaded page, whose own document has the headers.
void web_page_snapshot_restrictions_of_new_frame(Document& document_of_frame, Element const* container, Document& container_document, Document& document_of_page, u16 status, ReadonlySpan<LentHeader> headers, void* context, Restrictions::Callback callback)
{
    Restrictions restrictions { context, callback };
    auto sandboxing_flags = container_document.active_sandboxing_flag_set();
    if (auto const* iframe = as_if<HTML::HTMLIFrameElement>(container))
        sandboxing_flags |= HTML::iframe_sandboxing_flag_set(*iframe);
    restrictions.add_sandboxing_flags("sandboxing flags"sv, sandboxing_flags);

    // NB: The frames are made before the meta elements of the page are in it. Those of the frame come later.
    auto policy_container = policy_container_of_response(document_of_page, status, headers);
    HTML::apply_policies_of_meta_elements(policy_container, document_of_frame);
    restrictions.add_policy_container(policy_container);

    if (auto const* navigable_container = as_if<HTML::NavigableContainer>(container)) {
        restrictions.add_permissions_policy(HTML::create_a_permissions_policy(*navigable_container, document_of_frame.origin()));
    } else {
        restrictions.add_permissions_policy(PermissionsPolicy::create_a_permissions_policy_for_a_navigable(
            PermissionsPolicy::NavigableContainerPolicyInputs { container_document.permissions_policy(), container_document.origin(), {} }, document_of_frame.origin()));
    }

    // NB: A new document in a document of the page's origin takes the policy of the page.
    if (opener_policy_says_something_of(document_of_frame))
        restrictions.add_opener_policy(container_document.origin().is_same_origin(document_of_page.origin()) ? document_of_page.opener_policy() : HTML::OpenerPolicy {});

    if (!container)
        return;
    ContainerDocumentOrigins container_document_origins {
        .origin = container_document.origin(),
        .internal_ancestor_origin_objects_list = container_document.internal_ancestor_origin_objects_list().value_or({}),
    };
    restrictions.add_ancestor_origins(internal_ancestor_origin_objects_list_creation_steps(document_of_frame.origin(), container_document_origins, HTML::determine_iframe_element_referrer_policy(const_cast<Element*>(container))));
}

}
