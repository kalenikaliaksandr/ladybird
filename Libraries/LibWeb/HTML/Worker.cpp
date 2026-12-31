/*
 * Copyright (c) 2022, Ben Abraham <ben.d.abraham@gmail.com>
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

#include <LibCore/ThreadEventQueue.h>
#include <LibGC/Heap.h>
#include <LibURL/URL.h>
#include <LibWeb/HTML/EventLoop/EventLoop.h>
#include <LibWeb/HTML/MessagePort.h>
#include <LibWeb/HTML/Scripting/Environments.h>
#include <LibWeb/HTML/Worker.h>
#include <LibWeb/HTML/WorkerGlobalScope.h>
#include <LibWeb/Page/Page.h>
#include <LibWeb/Page/PageSnapshot.h>

namespace Web::HTML {

extern "C" {
// Declared in Bindings/Rust/src/html/worker.rs and Bindings/Rust/src/html/shared_worker.rs.
WorkerAgentParent* web_rust_worker_agent(Worker const*);

WorkerAgentParent* web_html_run_a_worker(DOM::EventTarget*, bool is_shared, bool extended_lifetime, URL::FFI::RustUrl const*, EnvironmentSettingsObject*, MessagePort*, FlatPtr name, Bindings::WorkerType, Bindings::RequestCredentials);
void web_html_terminate_worker_agent(WorkerAgentParent*);

// Declared in Bindings/Rust/src/snapshot/workers.rs.
u64 web_page_snapshot_token_of_worker(WorkerAgentParent*);
void web_page_snapshot_call_worker(WorkerAgentParent*, void* meeting);
void web_page_snapshot_describe_worker(WorkerAgentParent*, void* context, void (*)(void*, URL::FFI::RustUrl const*, FlatPtr name, Bindings::WorkerType, Bindings::RequestCredentials, bool extended_lifetime));
WorkerAgentParent* web_page_snapshot_run_worker(DOM::EventTarget*, URL::FFI::RustUrl const*, EnvironmentSettingsObject*, MessagePort*, FlatPtr name, Bindings::WorkerType, Bindings::RequestCredentials, void* meeting);
WorkerAgentParent* web_page_snapshot_run_shared_worker(DOM::EventTarget*, URL::FFI::RustUrl const*, EnvironmentSettingsObject*, MessagePort*, FlatPtr name, Bindings::WorkerType, Bindings::RequestCredentials, bool extended_lifetime, SharedWorkerOfSavedPage, void* meeting);
u64 web_page_snapshot_id_of_shared_worker(WorkerAgentParent*);
bool web_page_snapshot_ends_shared_worker_with_page(WorkerAgentParent*);
bool web_page_snapshot_is_shared_worker_still_to_be_connected(WorkerAgentParent*);
bool web_page_snapshot_call_shared_worker(WorkerAgentParent*, void* meeting);
bool web_page_snapshot_has_unhandled_messages_of_browser_process(EnvironmentSettingsObject*);

// Defined in Bindings/Rust/src/snapshot/workers.rs.
void web_page_snapshot_leave_meeting(void* meeting);
void web_page_snapshot_worker_is_busy(void* meeting);
void web_page_snapshot_collect_garbage();
bool web_page_snapshot_rest(void* meeting, WorkerGlobalScope*);
void web_page_snapshot_lend_saved_worker(void* meeting, void* context, void (*)(void*, URL::FFI::RustUrl const*, u16 status, double unsafe_worker_creation_time, bool has_own_controller), void (*)(void*, ReadonlyBytes name, ReadonlyBytes value));
bool web_page_snapshot_load_worker(void* meeting, WorkerGlobalScope*, void* context, bool (*ask_for_outside_ports)(void* context, void* meeting));
[[noreturn]] void web_page_snapshot_stand_still();
}

GC::Ptr<WorkerAgentParent> Worker::agent() const
{
    return web_rust_worker_agent(this);
}

WorkerAgentParent* web_html_run_a_worker(DOM::EventTarget* worker, bool is_shared, bool extended_lifetime, URL::FFI::RustUrl const* rust_url, EnvironmentSettingsObject* outside_settings, MessagePort* outside_port, FlatPtr name, Bindings::WorkerType type, Bindings::RequestCredentials credentials)
{
    URL::URL url;
    url.set_from_rust(*rust_url);
    WorkerOptions options;
    options.name = Utf16String::adopt_raw(name);
    options.type = type;
    options.credentials = credentials;
    return run_a_worker(*worker, is_shared ? AgentType::SharedWorker : AgentType::DedicatedWorker, extended_lifetime, url, *outside_settings, outside_port, options).ptr();
}

void web_html_terminate_worker_agent(WorkerAgentParent* agent)
{
    agent->terminate();
}

// https://html.spec.whatwg.org/multipage/workers.html#run-a-worker
GC::Ref<WorkerAgentParent> run_a_worker(GC::Ref<DOM::EventTarget> worker, AgentType agent_type, bool extended_lifetime, URL::URL const& url, EnvironmentSettingsObject& outside_settings, GC::Ptr<MessagePort> port, WorkerOptions const& options)
{
    // 1. Let is shared be true if worker is a SharedWorker object, and false otherwise.
    // NB: The caller passes the agent type that follows from it.

    // FIXME: 2. Let owner be the relevant owner to add given outside settings.

    // 3. Let unsafeWorkerCreationTime be the unsafe shared current time.

    // 4. Let agent be the result of obtaining a dedicated/shared worker agent given outside settings and is shared.
    //    Run the rest of these steps in that agent.

    // NB: Only SharedWorkerOptions has an extendedLifetime member, which the caller passes.

    // Note: This spawns a new process to act as the 'agent' for the worker.
    return WorkerAgentParent::create(url, options, extended_lifetime, port, outside_settings, worker, agent_type);
}

u64 web_page_snapshot_token_of_worker(WorkerAgentParent* agent)
{
    return agent->dedicated_worker_thread_link() ? agent->owner_token() : 0;
}

void web_page_snapshot_call_worker(WorkerAgentParent* agent, void* meeting)
{
    PageSnapshotMeeting share { meeting };
    if (auto link = agent->dedicated_worker_thread_link())
        link->call_to_rest_while_page_is_saved(move(share));
}

void web_page_snapshot_describe_worker(WorkerAgentParent* agent, void* context, void (*on_worker)(void*, URL::FFI::RustUrl const*, FlatPtr name, Bindings::WorkerType, Bindings::RequestCredentials, bool extended_lifetime))
{
    auto const& options = agent->worker_options();
    auto rust_url = agent->url().to_rust();
    on_worker(context, &rust_url, options.name.raw_identity(), options.type, options.credentials, agent->has_extended_lifetime());
}

WorkerAgentParent* web_page_snapshot_run_worker(DOM::EventTarget* worker, URL::FFI::RustUrl const* rust_url, EnvironmentSettingsObject* outside_settings, MessagePort* outside_port, FlatPtr name, Bindings::WorkerType type, Bindings::RequestCredentials credentials, void* meeting)
{
    URL::URL url;
    url.set_from_rust(*rust_url);
    WorkerOptions options;
    options.name = Utf16String::adopt_raw(name);
    options.type = type;
    options.credentials = credentials;
    return WorkerAgentParent::create(move(url), options, false, outside_port, *outside_settings, *worker, AgentType::DedicatedWorker, SharedWorkerOfSavedPage::No, PageSnapshotMeeting { meeting }).ptr();
}

WorkerAgentParent* web_page_snapshot_run_shared_worker(DOM::EventTarget* worker, URL::FFI::RustUrl const* rust_url, EnvironmentSettingsObject* outside_settings, MessagePort* outside_port, FlatPtr name, Bindings::WorkerType type, Bindings::RequestCredentials credentials, bool extended_lifetime, SharedWorkerOfSavedPage of_saved_page, void* meeting)
{
    URL::URL url;
    url.set_from_rust(*rust_url);
    WorkerOptions options;
    options.name = Utf16String::adopt_raw(name);
    options.type = type;
    options.credentials = credentials;
    return WorkerAgentParent::create(move(url), options, extended_lifetime, outside_port, *outside_settings, *worker, AgentType::SharedWorker, of_saved_page, PageSnapshotMeeting { meeting }).ptr();
}

bool web_page_snapshot_has_unhandled_messages_of_browser_process(EnvironmentSettingsObject* settings_object)
{
    return settings_object->page().client().has_unhandled_messages_of_browser_process();
}

u64 web_page_snapshot_id_of_shared_worker(WorkerAgentParent* agent)
{
    return agent->agent_id();
}

bool web_page_snapshot_ends_shared_worker_with_page(WorkerAgentParent* agent)
{
    return agent->page_client().is_only_owner_of_shared_worker(agent->agent_id());
}

bool web_page_snapshot_is_shared_worker_still_to_be_connected(WorkerAgentParent* agent)
{
    return agent->is_still_to_be_connected();
}

bool web_page_snapshot_call_shared_worker(WorkerAgentParent* agent, void* meeting)
{
    return agent->page_client().call_shared_worker_to_rest_while_page_is_saved(agent->agent_id(), PageSnapshotMeeting { meeting });
}

PageSnapshotMeeting::~PageSnapshotMeeting()
{
    if (m_meeting)
        web_page_snapshot_leave_meeting(m_meeting);
}

void PageSnapshotMeeting::say_that_worker_is_busy() const
{
    web_page_snapshot_worker_is_busy(m_meeting);
}

bool PageSnapshotMeeting::rest_while_page_is_saved(WorkerGlobalScope& global_scope) const
{
    auto& event_loop = current_event_loop();
    if (Core::ThreadEventQueue::current().is_processing_nested() || !event_loop.microtask_queue_empty() || !event_loop.task_queue().is_empty()) {
        say_that_worker_is_busy();
        return true;
    }
    web_page_snapshot_collect_garbage();
    return web_page_snapshot_rest(m_meeting, &global_scope);
}

PageSnapshotMeeting::SavedWorker PageSnapshotMeeting::saved_worker() const
{
    SavedWorker saved_worker;
    web_page_snapshot_lend_saved_worker(
        m_meeting, &saved_worker,
        [](void* context, URL::FFI::RustUrl const* url, u16 status, double unsafe_worker_creation_time, bool has_own_controller) {
            auto& saved_worker = *static_cast<SavedWorker*>(context);
            saved_worker.url.set_from_rust(*url);
            saved_worker.status = status;
            saved_worker.unsafe_worker_creation_time = unsafe_worker_creation_time;
            saved_worker.has_own_controller = has_own_controller;
        },
        [](void* context, ReadonlyBytes name, ReadonlyBytes value) {
            static_cast<SavedWorker*>(context)->header_list.append({ ByteString { name }, ByteString { value } });
        });
    return saved_worker;
}

bool PageSnapshotMeeting::load_saved_worker(WorkerGlobalScope& global_scope, Function<Optional<Vector<OutsidePort>>()> ask_for_outside_ports) const
{
    return web_page_snapshot_load_worker(m_meeting, &global_scope, &ask_for_outside_ports, [](void* context, void* meeting) {
        auto outside_ports = (*static_cast<Function<Optional<Vector<OutsidePort>>()>*>(context))();
        return outside_ports.has_value() && give_ports_to_saved_shared_worker(meeting, outside_ports.release_value());
    });
}

void PageSnapshotMeeting::stand_still_until_the_process_ends()
{
    web_page_snapshot_stand_still();
}

}
