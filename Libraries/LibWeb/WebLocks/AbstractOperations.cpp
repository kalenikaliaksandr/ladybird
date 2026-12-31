/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

#include <LibGC/Function.h>
#include <LibWeb/HTML/EventLoop/EventLoop.h>
#include <LibWeb/HTML/Scripting/Agent.h>
#include <LibWeb/HTML/Scripting/Environments.h>
#include <LibWeb/HTML/Scripting/TemporaryExecutionContext.h>
#include <LibWeb/Page/Page.h>
#include <LibWeb/WebIDL/CallbackType.h>
#include <LibWeb/WebLocks/AbstractOperations.h>
#include <LibWebCommon/WebLocks/Messages.h>

GC_UNTRACED_CAPTURE(Web::WebLocks::Notice);

namespace Web::WebLocks {

extern "C" {
void web_locks_queue_task(HTML::EnvironmentSettingsObject*, GC::Cell*, void (*steps)(void*));
void web_locks_queue_callback_task(WebIDL::CallbackType*, GC::Cell*, void (*steps)(void*));
void web_locks_request(HTML::EnvironmentSettingsObject*, u64, FlatPtr name, bool shared, bool if_available, bool steal);
void web_locks_query(HTML::EnvironmentSettingsObject*, u64);
void web_locks_abort(HTML::EnvironmentSettingsObject*, u64);
void web_locks_release(HTML::EnvironmentSettingsObject*, u64);
bool web_locks_hold_again(HTML::EnvironmentSettingsObject*, u64, FlatPtr name, bool shared);
void web_locks_read_snapshot(Notice const&, void*, void (*)(void*, FlatPtr, FlatPtr, bool, bool));

void web_rust_web_locks_granted(u64);
void web_rust_web_locks_unavailable(u64);
void web_rust_web_locks_stolen(u64);
void web_rust_web_locks_released(u64);
void web_rust_web_locks_refused(u64);
void web_rust_web_locks_snapshot(u64, Notice const&);
}

// https://w3c.github.io/web-locks/#lock-task-queue
static HTML::ParallelQueue& lock_task_queue()
{
    // A user agent has a lock task queue which is the result of starting a new parallel queue.
    // The agents send their operations to Hub and receive the results in order on this queue.
    auto& agent = HTML::surrounding_agent();
    if (!agent.lock_task_queue)
        agent.lock_task_queue = HTML::ParallelQueue::create();
    return *agent.lock_task_queue;
}

void web_locks_queue_task(HTML::EnvironmentSettingsObject* settings_object, GC::Cell* cell, void (*steps)(void*))
{
    lock_task_queue().enqueue(GC::create_function(GC::Heap::the(), GC::captures(GC::Ref { *settings_object }, GC::Ref { *cell }, steps), [](auto& settings_object, auto& cell, auto& steps) {
        HTML::TemporaryExecutionContext execution_context { settings_object, HTML::TemporaryExecutionContext::CallbacksEnabled::Yes };
        steps(cell.ptr());
    }));
}

void web_locks_queue_callback_task(WebIDL::CallbackType* callback, GC::Cell* cell, void (*steps)(void*))
{
    HTML::queue_global_task(HTML::Task::Source::WebLocks, callback->callback_context(), GC::create_function(GC::Heap::the(), GC::captures(GC::Ref { *callback }, GC::Ref { *cell }, steps), [](auto& callback, auto& cell, auto& steps) {
        HTML::TemporaryExecutionContext execution_context { callback->callback_context(), HTML::TemporaryExecutionContext::CallbacksEnabled::Yes };
        steps(cell.ptr());
    }));
}

void web_locks_request(HTML::EnvironmentSettingsObject* settings, u64 id, FlatPtr name, bool shared, bool if_available, bool steal)
{
    settings->page().client().send_web_lock_command({ settings->id(), Operation::Request, id, Utf16String::from_raw(name), shared, if_available, steal });
}

void web_locks_query(HTML::EnvironmentSettingsObject* settings, u64 id)
{
    settings->page().client().send_web_lock_command({ settings->id(), Operation::Query, id });
}

void web_locks_abort(HTML::EnvironmentSettingsObject* settings, u64 id)
{
    settings->page().client().send_web_lock_command({ settings->id(), Operation::Abort, id });
}

void web_locks_release(HTML::EnvironmentSettingsObject* settings, u64 id)
{
    settings->page().client().send_web_lock_command({ settings->id(), Operation::Release, id });
}

bool web_locks_hold_again(HTML::EnvironmentSettingsObject* settings, u64 id, FlatPtr name, bool shared)
{
    return settings->page().client().hold_web_lock_again({ settings->id(), Operation::Request, id, Utf16String::from_raw(name), shared });
}

void web_locks_read_snapshot(Notice const& notice, void* context, void (*append)(void*, FlatPtr, FlatPtr, bool, bool))
{
    for (auto const& lock : notice.locks)
        append(context, Utf16String { lock.name }.into_raw(), Utf16String::from_utf8(lock.client_id.to_string()).into_raw(), lock.shared, lock.held);
}

void deliver_notice(Notice notice)
{
    lock_task_queue().enqueue(GC::create_function(GC::Heap::the(), GC::captures(move(notice)), [](auto& notice) {
        switch (notice.outcome) {
        case Outcome::Granted:
            return web_rust_web_locks_granted(notice.id);
        case Outcome::Unavailable:
            return web_rust_web_locks_unavailable(notice.id);
        case Outcome::Stolen:
            return web_rust_web_locks_stolen(notice.id);
        case Outcome::Released:
            return web_rust_web_locks_released(notice.id);
        case Outcome::Snapshot:
            return web_rust_web_locks_snapshot(notice.id, notice);
        case Outcome::Refused:
            return web_rust_web_locks_refused(notice.id);
        }
    }));
}

}
