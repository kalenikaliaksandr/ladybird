/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

#pragma once

#include <AK/Function.h>
#include <AK/JsonArray.h>
#include <AK/Time.h>
#include <AK/Vector.h>
#include <AK/WeakPtr.h>
#include <AK/Weakable.h>
#include <LibCore/Forward.h>
#include <LibIPC/Reply.h>
#include <LibWebCommon/HTML/CrossProcessId.h>
#include <LibWebCommon/Page/PartAtRest.h>
#include <LibWebView/Forward.h>

namespace WebView {

// Brings the documents of a tab to a common rest, whatever processes have them: all of them stand still, and nothing that
// one process sent to another by way of this one is still to arrive. There is no moment at which all stop. Each process
// stops on its own, and it is a common rest if no message came to one after it had stopped:
//
//  1. Each process is asked to have its documents stand still. What it sent before it answers is passed on before the
//     answer is read here, and so is there before what this process sends next.
//  2. Once all have answered, each is asked in the same turn of the event loop whether something came since it stopped. If
//     so, all go on, and there is another try. What a process would send after its answer comes after that of the others.
//  3. If nothing came, that was the common rest.
//
// A port that leads from one process to another doesn't go this way, so a message can be on its way over it. Whatever
// happens, all processes go on: when this is done, when it fails and when it is destroyed.
class PartsAtRest final : public Weakable<PartsAtRest> {
    AK_MAKE_NONCOPYABLE(PartsAtRest);
    AK_MAKE_NONMOVABLE(PartsAtRest);

public:
    AK_ALLOC_WITH_KMALLOC;

    struct Part {
        NonnullRefPtr<WebContentPage> page;
        Web::PartAtRest answer {};
        u64 messages_sent_to_process { 0 };
    };
    struct Result {
        bool is_common_rest { false };
        // Why each try failed that did.
        Vector<String> failed_tries;
        AK::Duration time_at_rest;
        Vector<Part> parts;
    };

    PartsAtRest(CanonicalTraversable const&, AK::Duration limit, Function<void(Result)> on_done);
    ~PartsAtRest();

    // NB: `on_done` can be called before this returns, and it can destroy this.
    void start();

    // How long all stand still before they are asked what came.
    void set_time_at_rest_for_testing(AK::Duration time) { m_time_at_rest_for_testing = time; }

private:
    struct DocumentOfFrame {
        Web::HTML::CrossProcessId navigable;
        Web::HTML::CrossProcessId document;
        bool operator==(DocumentOfFrame const&) const = default;
    };

    // What keeps the tab from a common rest for now, or for as long as it is as it is.
    StringView passing_obstacle() const;
    StringView lasting_obstacle() const;
    Vector<DocumentOfFrame> documents() const;

    void try_once();
    void did_come_to_rest(IPC::ReplyOr<String>);
    void look_again();
    void did_look_again(size_t index, IPC::ReplyOr<Web::PartAtRest>);
    void did_not_answer_in_time();
    void try_again_later(StringView why);
    void finish(bool is_common_rest);
    void let_all_go_on(bool will_be_asked_again);
    void run_after(AK::Duration, void (PartsAtRest::*)());

    WeakPtr<CanonicalTraversable> m_traversable;
    Function<void(Result)> m_on_done;
    MonotonicTime m_deadline;
    AK::Duration m_limit_of_try;
    AK::Duration m_pause_before_next_try;
    AK::Duration m_time_at_rest_for_testing;

    // Tells the answers of this try from those of an earlier one, which can come late.
    u64 m_number_of_try { 0 };
    Vector<Part> m_parts;
    Vector<DocumentOfFrame> m_documents;
    size_t m_answers_to_come { 0 };
    Optional<MonotonicTime> m_time_of_first_answer;
    // All that were ever asked to stand still.
    Vector<NonnullRefPtr<WebContentPage>> m_pages_to_let_go_on;
    Vector<String> m_failed_tries;
    RefPtr<Core::Timer> m_timer;
};

// Brings a tab to a common rest a number of times, and describes as JSON how that went and what went over the ports that
// lead from one process to another meanwhile.
class RestsForTesting final {
    AK_MAKE_NONCOPYABLE(RestsForTesting);
    AK_MAKE_NONMOVABLE(RestsForTesting);

public:
    AK_ALLOC_WITH_KMALLOC;

    struct Options {
        size_t times { 1 };
        AK::Duration time_at_rest;
        AK::Duration limit;
    };
    RestsForTesting(CanonicalTraversable const&, Options, Function<void(String)> on_done);
    ~RestsForTesting();

    void start();
    // NB: `on_done` can destroy this.
    void finish();

private:
    struct Port {
        WebContentPage const* page { nullptr };
        u64 number { 0 };
        u64 messages_at_first { 0 };
        u64 messages { 0 };
    };

    void did_rest(PartsAtRest::Result);

    WeakPtr<CanonicalTraversable> m_traversable;
    Options m_options;
    Function<void(String)> m_on_done;
    OwnPtr<PartsAtRest> m_parts_at_rest;
    JsonArray m_rests;
    Vector<Port> m_ports;
    Optional<i64> m_messages_on_their_way_at_first;
    RefPtr<Core::Timer> m_timer;
};

}
