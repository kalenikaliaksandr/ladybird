/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

#include <AK/AllOf.h>
#include <AK/JsonObject.h>
#include <LibCore/Timer.h>
#include <LibIPC/Transport.h>
#include <LibWebView/CanonicalDocument.h>
#include <LibWebView/CanonicalTraversable.h>
#include <LibWebView/PartsAtRest.h>
#include <LibWebView/WebContentClient.h>
#include <LibWebView/WebContentPage.h>
#include <LibWebView/WebWorkerClient.h>
#include <LibWebView/WorkerAgentManager.h>

namespace WebView {

// NB: A process that is quick stands still for as long as a slow one takes.
static constexpr auto limit_of_first_try = AK::Duration::from_milliseconds(50);
static constexpr auto longest_limit = AK::Duration::from_milliseconds(400);
static constexpr auto first_pause = AK::Duration::from_milliseconds(20);
static constexpr auto longest_pause = AK::Duration::from_milliseconds(320);
static constexpr auto time_for_answer_to_arrive = AK::Duration::from_milliseconds(100);

PartsAtRest::PartsAtRest(CanonicalTraversable const& traversable, AK::Duration limit, Function<void(Result)> on_done)
    : m_traversable(traversable.make_weak_ptr<CanonicalTraversable>())
    , m_on_done(move(on_done))
    , m_deadline(MonotonicTime::now() + limit)
    , m_limit_of_try(limit_of_first_try)
    , m_pause_before_next_try(first_pause)
{
}

PartsAtRest::~PartsAtRest()
{
    let_all_go_on(false);
}

void PartsAtRest::start()
{
    try_once();
}

StringView PartsAtRest::passing_obstacle() const
{
    if (m_traversable->has_pending_history_steps() || m_traversable->is_checking_if_unloading_is_canceled())
        return "a step of its history"sv;
    auto is_navigating = false;
    m_traversable->for_each_in_inclusive_subtree([&](CanonicalNavigable const& navigable) {
        is_navigating |= navigable.is_navigating();
        return is_navigating ? IterationDecision::Break : IterationDecision::Continue;
    });
    return is_navigating ? "a navigation"sv : StringView {};
}

StringView PartsAtRest::lasting_obstacle() const
{
    for (auto const& part : m_parts) {
        auto& client = part.page->client();
        auto has_other_pages = false;
        client.for_each_page([&](WebContentPage& page) {
            has_other_pages |= &page != part.page.ptr();
            return IterationDecision::Continue;
        });
        if (has_other_pages)
            return "OtherPagesInRenderer"sv;
        // FIXME: Have the workers rest as well. What they send doesn't come over the connection of their page.
        auto has_workers = false;
        WorkerAgentManager::the().for_each_client([&](WebWorkerClient& worker) {
            has_workers |= worker.host() == &client;
            return IterationDecision::Continue;
        });
        if (has_workers)
            return "HasWorkers"sv;
    }
    return {};
}

Vector<PartsAtRest::DocumentOfFrame> PartsAtRest::documents() const
{
    Vector<DocumentOfFrame> documents;
    m_traversable->for_each_in_inclusive_subtree([&](CanonicalNavigable const& navigable) {
        documents.append({ navigable.id(), navigable.active_document().id() });
        return IterationDecision::Continue;
    });
    return documents;
}

void PartsAtRest::run_after(AK::Duration time, void (PartsAtRest::*steps)())
{
    m_timer = Core::Timer::create_single_shot(time, [this, steps] { (this->*steps)(); });
    m_timer->start();
}

void PartsAtRest::try_once()
{
    auto number = ++m_number_of_try;
    auto end = [&](StringView why) {
        m_failed_tries.append(MUST(String::from_utf8(why)));
        finish(false);
    };
    if (!m_traversable)
        return end("the tab is gone"sv);

    m_parts.clear();
    auto lacks_process = false;
    m_traversable->for_each_in_inclusive_subtree([&](CanonicalNavigable const& navigable) {
        auto const& host = navigable.active_document().host();
        if (!host || !host->is_open())
            lacks_process = true;
        else if (!any_of(m_parts, [&](auto const& part) { return part.page.ptr() == host.ptr(); }))
            m_parts.append({ .page = *host });
        return IterationDecision::Continue;
    });
    if (lacks_process)
        return end("a process is gone"sv);
    if (auto obstacle = lasting_obstacle(); !obstacle.is_empty())
        return end(obstacle);
    if (auto obstacle = passing_obstacle(); !obstacle.is_empty())
        return try_again_later(obstacle);

    m_documents = documents();
    m_answers_to_come = m_parts.size();
    run_after(m_limit_of_try + time_for_answer_to_arrive, &PartsAtRest::did_not_answer_in_time);
    for (auto const& part : m_parts) {
        if (!m_pages_to_let_go_on.contains_slow(part.page)) {
            m_pages_to_let_go_on.append(part.page);
            // NB: A busy system can hold a process in the background up for longer than all others may stand still.
            part.page->client().did_change_activity();
        }
        part.page->async_come_to_rest(m_limit_of_try, [weak_this = make_weak_ptr(), number](IPC::ReplyOr<String> reply) {
            if (weak_this && weak_this->m_number_of_try == number)
                weak_this->did_come_to_rest(move(reply));
        });
    }
}

void PartsAtRest::did_come_to_rest(IPC::ReplyOr<String> reply)
{
    if (reply.is_error()) {
        m_failed_tries.append("a process is gone"_string);
        return finish(false);
    }
    if (!reply.value().is_empty())
        return try_again_later(MUST(String::formatted("a process was busy with {}", reply.value())));
    if (!m_time_of_first_answer.has_value())
        m_time_of_first_answer = MonotonicTime::now();
    if (--m_answers_to_come != 0)
        return;
    if (m_time_at_rest_for_testing.is_zero())
        return look_again();
    run_after(m_time_at_rest_for_testing, &PartsAtRest::look_again);
}

void PartsAtRest::look_again()
{
    // NB: One can end after its answer, while the others are still coming to rest.
    if (!all_of(m_parts, [](auto const& part) { return part.page->is_open(); })) {
        m_failed_tries.append("a process is gone"_string);
        return finish(false);
    }
    if (!m_traversable || documents() != m_documents)
        return try_again_later("a frame has another document"sv);
    if (auto obstacle = passing_obstacle(); !obstacle.is_empty())
        return try_again_later(obstacle);

    m_answers_to_come = m_parts.size();
    run_after(m_limit_of_try + time_for_answer_to_arrive, &PartsAtRest::did_not_answer_in_time);
    // NB: No process may be asked later than in this turn: it could have got a message by then that another one sent after
    //     it had answered.
    for (size_t i = 0; i < m_parts.size(); ++i) {
        m_parts[i].page->async_look_again_at_rest([weak_this = make_weak_ptr(), number = m_number_of_try, i](IPC::ReplyOr<Web::PartAtRest> reply) {
            if (weak_this && weak_this->m_number_of_try == number)
                weak_this->did_look_again(i, move(reply));
        });
    }
    for (auto& part : m_parts)
        part.messages_sent_to_process = part.page->client().transport().number_of_posted_messages();
}

void PartsAtRest::did_look_again(size_t index, IPC::ReplyOr<Web::PartAtRest> reply)
{
    if (reply.is_error()) {
        m_failed_tries.append("a process is gone"_string);
        return finish(false);
    }
    m_parts[index].answer = reply.release_value();
    if (auto const& came = m_parts[index].answer.came; !came.is_empty())
        return try_again_later(MUST(String::formatted("a process got {}", MUST(String::join(", "sv, came)))));
    if (--m_answers_to_come != 0)
        return;

    // NB: A process at rest sends nothing that would go to another one. If it did so before its last answer, that has been
    //     passed on by now, and the other one had looked before it came.
    for (auto const& part : m_parts) {
        if (!part.page->is_open() || part.page->client().transport().number_of_posted_messages() != part.messages_sent_to_process)
            return try_again_later("a message was sent to a process while it was asked"sv);
    }
    if (!m_traversable || documents() != m_documents)
        return try_again_later("a frame has another document"sv);
    if (auto obstacle = passing_obstacle(); !obstacle.is_empty())
        return try_again_later(obstacle);
    finish(true);
}

void PartsAtRest::did_not_answer_in_time()
{
    try_again_later("a process did not answer in time"sv);
}

void PartsAtRest::try_again_later(StringView why)
{
    ++m_number_of_try;
    m_failed_tries.append(MUST(String::from_utf8(why)));
    if (MonotonicTime::now() + m_pause_before_next_try >= m_deadline)
        return finish(false);
    let_all_go_on(true);
    m_time_of_first_answer = {};
    run_after(m_pause_before_next_try, &PartsAtRest::try_once);
    m_pause_before_next_try = min(m_pause_before_next_try + m_pause_before_next_try, longest_pause);
    m_limit_of_try = min(m_limit_of_try + m_limit_of_try, longest_limit);
}

void PartsAtRest::finish(bool is_common_rest)
{
    ++m_number_of_try;
    m_timer = nullptr;
    let_all_go_on(false);
    Result result {
        .is_common_rest = is_common_rest,
        .failed_tries = move(m_failed_tries),
        .time_at_rest = m_time_of_first_answer.has_value() ? MonotonicTime::now() - *m_time_of_first_answer : AK::Duration::zero(),
        .parts = move(m_parts),
    };
    auto on_done = move(m_on_done);
    on_done(move(result));
}

void PartsAtRest::let_all_go_on(bool will_be_asked_again)
{
    for (auto const& page : m_pages_to_let_go_on) {
        if (page->is_open())
            page->async_let_part_go_on(will_be_asked_again);
    }
    if (!will_be_asked_again)
        m_pages_to_let_go_on.clear();
}

static constexpr auto pause_between_rests_for_testing = AK::Duration::from_milliseconds(20);

RestsForTesting::RestsForTesting(CanonicalTraversable const& traversable, Options options, Function<void(String)> on_done)
    : m_traversable(traversable.make_weak_ptr<CanonicalTraversable>())
    , m_options(options)
    , m_on_done(move(on_done))
{
}

RestsForTesting::~RestsForTesting() = default;

void RestsForTesting::start()
{
    m_parts_at_rest = nullptr;
    if (!m_traversable || m_rests.size() >= m_options.times)
        return finish();
    m_parts_at_rest = make<PartsAtRest>(*m_traversable, m_options.limit, [this](PartsAtRest::Result result) { did_rest(move(result)); });
    m_parts_at_rest->set_time_at_rest_for_testing(m_options.time_at_rest);
    m_parts_at_rest->start();
}

void RestsForTesting::did_rest(PartsAtRest::Result result)
{
    JsonArray failed_tries;
    for (auto const& why : result.failed_tries)
        failed_tries.must_append(why);
    JsonObject rest;
    rest.set("is_common"sv, result.is_common_rest);
    rest.set("failed_tries"sv, move(failed_tries));
    rest.set("milliseconds"sv, static_cast<double>(result.time_at_rest.to_microseconds()) / 1000);
    rest.set("processes"sv, result.parts.size());
    if (result.is_common_rest) {
        i64 messages_on_their_way = 0;
        for (auto const& part : result.parts) {
            messages_on_their_way += static_cast<i64>(part.answer.messages_posted) - static_cast<i64>(part.answer.messages_delivered);
            for (auto const& port : part.answer.ports) {
                auto known_port = m_ports.find_if([&](auto const& known) { return known.page == part.page.ptr() && known.number == port.number; });
                if (known_port.is_end())
                    m_ports.append({ part.page.ptr(), port.number, port.messages, port.messages });
                else
                    known_port->messages = port.messages;
            }
        }
        // NB: What frames sent and got that are gone was counted at one end only.
        if (!m_messages_on_their_way_at_first.has_value())
            m_messages_on_their_way_at_first = messages_on_their_way;
        rest.set("messages_on_their_way"sv, messages_on_their_way - *m_messages_on_their_way_at_first);
    }
    m_rests.must_append(move(rest));
    // NB: This is called from the one that is to be destroyed.
    m_timer = Core::Timer::create_single_shot(pause_between_rests_for_testing, [this] { start(); });
    m_timer->start();
}

void RestsForTesting::finish()
{
    m_timer = nullptr;
    m_parts_at_rest = nullptr;
    JsonArray ports;
    for (auto const& port : m_ports)
        ports.must_append(port.messages - port.messages_at_first);
    JsonObject report;
    report.set("rests"sv, move(m_rests));
    report.set("messages_on_each_port"sv, move(ports));
    auto on_done = move(m_on_done);
    on_done(report.serialized());
}

}
