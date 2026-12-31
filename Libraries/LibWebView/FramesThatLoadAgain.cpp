/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

#include <AK/AnyOf.h>
#include <AK/RefCounted.h>
#include <LibHTTP/HeaderList.h>
#include <LibWebView/CanonicalDocument.h>
#include <LibWebView/CanonicalTraversable.h>
#include <LibWebView/CanonicalWindow.h>
#include <LibWebView/FramesThatLoadAgain.h>
#include <LibWebView/WebContentPage.h>

namespace WebView {

static bool is_inside_of_frame_of_another_process(CanonicalNavigable const& navigable, WebContentPage const* page)
{
    for (auto const* parent = navigable.parent(); parent; parent = parent->parent()) {
        if (parent->active_document().host() != page)
            return true;
    }
    return false;
}

static bool has_history(CanonicalTraversable const& traversable, CanonicalNavigable const& frame)
{
    auto entries = traversable.session_history().get_session_history_entries(frame);
    if (!entries.has_value() || entries->size() != 1)
        return true;
    // NB: A window that script gave a name has it for as long as it is there, whatever it loads.
    auto const& name_of_container = frame.container()->element.name;
    return frame.target_name() != (name_of_container.has_value() ? name_of_container->to_utf16_string() : Utf16String {});
}

// Whether script changed what the element of the frame allows since the document was loaded.
static bool would_get_other_rights(CanonicalNavigable const& frame)
{
    auto const& document = frame.active_document();
    auto sandboxing_flags = frame.snapshot_target_snapshot_params().sandboxing_flags | document.csp_derived_sandboxing_flags();
    if (sandboxing_flags != document.active_sandboxing_flag_set())
        return true;
    // NB: What the document declares itself comes with its response again.
    auto permissions_policy = frame.create_a_permissions_policy_from_a_response(document.origin(), HTTP::HeaderList::create());
    // NB: A frame that loads again may not take the focus, whatever its element says.
    auto may_take_focus = to_underlying(Web::PermissionsPolicy::PolicyControlledFeature::FocusWithoutUserActivation);
    permissions_policy.inherited_policy[may_take_focus] = document.permissions_policy().inherited_policy[may_take_focus];
    return permissions_policy.inherited_policy != document.permissions_policy().inherited_policy;
}

Vector<ReasonNotToSave> what_keeps_frames_from_loading_again(CanonicalTraversable const& traversable)
{
    auto const* page = traversable.active_document().host().ptr();
    auto page_has_frame_inside = false;
    auto was_used = false;
    auto talks = false;
    auto have_history = false;
    auto have_other_rights = false;
    traversable.for_each_in_inclusive_subtree([&](CanonicalNavigable const& navigable) {
        auto const& document = navigable.active_document();
        auto is_inside = is_inside_of_frame_of_another_process(navigable, page);
        if (document.host() == page && !is_inside)
            return IterationDecision::Continue;
        // NB: The page can reach into the document of such a frame, of which the browser hears nothing.
        page_has_frame_inside |= document.host() == page;
        was_used |= document.relevant_global_object().has_sticky_activation()
            || traversable.focused_navigable_id() == navigable.id()
            || (document.host() && document.host()->user_did_something());
        talks |= navigable.has_exchanged_messages_across_processes();
        have_history |= has_history(traversable, navigable);
        have_other_rights |= !is_inside && would_get_other_rights(navigable);
        return IterationDecision::Continue;
    });

    Vector<ReasonNotToSave> reasons;
    if (page_has_frame_inside)
        reasons.append({ "PageReachesIntoFrame"sv });
    if (was_used)
        reasons.append({ "FrameWasUsed"sv });
    if (talks)
        reasons.append({ "FrameTalks"sv });
    if (have_history)
        reasons.append({ "FrameHasHistory"sv });
    if (have_other_rights)
        reasons.append({ "FrameHadOtherRights"sv });
    return reasons;
}

struct AnswersOfFrames : public RefCounted<AnswersOfFrames> {
    AnswersOfFrames(CanonicalTraversable const& traversable, Function<void(String)> on_done)
        : traversable(traversable.make_weak_ptr<CanonicalTraversable>())
        , on_done(move(on_done))
    {
    }

    void did_answer(String answer)
    {
        if (!answer.is_empty())
            traces = move(answer);
        if (--answers_to_come != 0)
            return;
        if (!traces.is_empty())
            return on_done(MUST(String::formatted("FrameWasUsed: {}", traces)));
        // NB: The frames went on while the page was saved, and one of them may have sent its first message.
        on_done(traversable ? MUST(String::from_byte_string(names_of(what_keeps_frames_from_loading_again(*traversable)))) : "the tab is gone"_string);
    }

    WeakPtr<CanonicalTraversable> traversable;
    Function<void(String)> on_done;
    String traces;
    // NB: One is for the caller, which is still asking.
    size_t answers_to_come { 1 };
};

void ask_what_keeps_frames_from_loading_again(CanonicalTraversable const& traversable, Function<void(String reasons)> on_done)
{
    auto const& page = traversable.active_document().host();
    Vector<NonnullRefPtr<WebContentPage>> pages;
    auto answers = adopt_ref(*new AnswersOfFrames(traversable, move(on_done)));
    traversable.for_each_in_inclusive_subtree([&](CanonicalNavigable const& navigable) {
        auto const& host = navigable.active_document().host();
        if (host == page)
            return IterationDecision::Continue;
        if (!host || !host->is_open())
            answers->traces = "not known, as its process is gone"_string;
        else if (!any_of(pages, [&](auto const& other) { return other.ptr() == host.ptr(); }))
            pages.append(*host);
        return IterationDecision::Continue;
    });
    for (auto const& host : pages) {
        ++answers->answers_to_come;
        host->async_find_traces_of_user([answers](IPC::ReplyOr<String> reply) {
            answers->did_answer(reply.is_error() ? "not known, as its process is gone"_string : reply.release_value());
        });
    }
    answers->did_answer({});
}

}
