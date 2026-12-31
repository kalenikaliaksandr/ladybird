/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

#include <AK/NeverDestroyed.h>
#include <LibCore/EventLoop.h>
#include <LibCore/ThreadEventQueue.h>
#include <LibCore/Timer.h>
#include <LibGC/Root.h>
#include <LibWeb/Page/Page.h>
#include <LibWeb/Page/PageSnapshot.h>
#include <LibWeb/Page/PartAtRest.h>

namespace Web {

// Implemented in Bindings/Rust/src/html/message_port.rs.
extern "C" void web_message_port_for_each_to_other_process(void* context, void (*callback)(void* context, u64 number, u64 messages));

// NB: Other processes of the tab may stand still already, and wait for this one.
static constexpr auto pause_between_looks = AK::Duration::from_milliseconds(5);

class PartComingToRest final : public RefCounted<PartComingToRest> {
public:
    static RefPtr<PartComingToRest>& current()
    {
        static NeverDestroyed<RefPtr<PartComingToRest>> part;
        return *part;
    }

    PartComingToRest(Page& page, AK::Duration limit, Function<void(String)> on_done)
        : m_page(GC::make_root(page))
        , m_deadline(MonotonicTime::now() + limit)
        , m_on_done(move(on_done))
    {
    }

    Page& page() { return *m_page; }

    void start()
    {
        // NB: Telling the page runs script, so it needs an event of its own.
        Core::deferred_invoke([self = NonnullRefPtr { *this }] { self->tell_page_once_quiet(); });
    }

    void finish(String what_keeps_it_busy)
    {
        m_timer = nullptr;
        if (current() == this)
            current() = nullptr;
        if (auto on_done = move(m_on_done))
            on_done(move(what_keeps_it_busy));
    }

private:
    bool is_over() const { return !m_on_done; }

    void look_again_later(StringView what_keeps_it_busy)
    {
        if (MonotonicTime::now() >= m_deadline)
            return finish(MUST(String::from_utf8(what_keeps_it_busy)));
        // NB: current() keeps this for as long as the timer runs.
        m_timer = Core::Timer::create_single_shot(pause_between_looks, [this] { start(); });
        m_timer->start();
    }

    void tell_page_once_quiet()
    {
        if (is_over())
            return;
        if (Core::ThreadEventQueue::current().is_processing_nested())
            return look_again_later("a script that waits for a nested event loop"sv);
        if (!event_loop_is_quiet())
            return look_again_later("tasks"sv);
        page().tell_documents_to_freeze();
        Core::EventLoop::current().run_between_pumps([self = NonnullRefPtr { *this }] {
            self->stand_still();
            return Core::BetweenPumps::Done;
        });
    }

    void stand_still()
    {
        if (is_over())
            return;
        // NB: The page may have started something when it was told to freeze.
        if (!event_loop_is_quiet())
            return look_again_later("tasks of its freeze event"sv);
        finish(page().freeze_documents() ? String {} : "nothing, as it has no document"_string);
    }

    GC::Root<Page> m_page;
    MonotonicTime m_deadline;
    Function<void(String)> m_on_done;
    RefPtr<Core::Timer> m_timer;
};

void bring_part_to_rest(Page& page, AK::Duration limit, Function<void(String)> on_done)
{
    if (PartComingToRest::current() || page.has_frozen_documents() || is_saving_a_page())
        return on_done("being saved already"_string);
    auto part = adopt_ref(*new PartComingToRest(page, limit, move(on_done)));
    PartComingToRest::current() = part;
    part->start();
}

void let_part_go_on(Page& page, bool will_be_asked_again)
{
    if (RefPtr part = PartComingToRest::current(); part && &part->page() == &page)
        part->finish("a request to go on"_string);
    if (will_be_asked_again)
        page.thaw_documents();
    else
        page.let_documents_go_on();
}

Vector<PortToOtherProcess> ports_to_other_processes()
{
    Vector<PortToOtherProcess> ports;
    web_message_port_for_each_to_other_process(&ports, [](void* context, u64 number, u64 messages) {
        static_cast<Vector<PortToOtherProcess>*>(context)->append({ number, messages });
    });
    return ports;
}

}
