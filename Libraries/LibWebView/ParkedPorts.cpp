/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

#include <AK/Array.h>
#include <AK/NeverDestroyed.h>
#include <AK/Random.h>
#include <LibCore/EventLoop.h>
#include <LibIPC/Attachment.h>
#include <LibIPC/Message.h>
#include <LibIPC/Transport.h>
#include <LibWebView/ParkedPorts.h>

namespace WebView {

// What a parked end sends to the other one last, which no port ever gets to see.
static ReadonlyBytes last_message()
{
    static NeverDestroyed<Array<u8, 32>> bytes { get_random<Array<u8, 32>>() };
    return bytes->span();
}

// Both ends are in this process.
static constexpr auto time_for_last_message = AK::Duration::from_seconds(2);
// Two parked ports with one link are no ends of each other if a process lies about them, which must not cost the time above
// again and again.
static constexpr auto time_for_last_message_after_one_got_lost = AK::Duration::from_milliseconds(50);

Vector<ParkedPorts*>& ParkedPorts::all()
{
    static NeverDestroyed<Vector<ParkedPorts*>> all;
    return *all;
}

ParkedPorts::Port* ParkedPorts::other_end_of(Port const& port)
{
    if (port.link == 0)
        return nullptr;
    for (auto* ports : all()) {
        for (auto& other : ports->m_ports) {
            if (other.ptr() != &port && other->link == port.link)
                return other.ptr();
        }
    }
    return nullptr;
}

bool ParkedPorts::are_both_ends_parked(u64 link)
{
    size_t count = 0;
    for (auto const* ports : all()) {
        for (auto const& port : ports->m_ports)
            count += port->link == link;
    }
    return count >= 2;
}

ErrorOr<NonnullOwnPtr<ParkedPorts>> ParkedPorts::create(Vector<Web::OutsidePort> outside_ports, Function<void()> on_too_much)
{
    auto parked_ports = adopt_own(*new ParkedPorts(move(on_too_much)));
    for (auto& outside_port : outside_ports) {
        // NB: Another process gave the number.
        auto link = outside_port.transport.has_value() ? outside_port.link : 0;
        if (link != 0 && are_both_ends_parked(link))
            return Error::from_string_literal("A channel between ports has more than two ends");
        auto port = adopt_own(*new Port { .owner = *parked_ports, .number = outside_port.number, .link = link });
        for (auto& message : outside_port.messages)
            parked_ports->add(*port, move(message));
        if (outside_port.transport.has_value())
            TRY(parked_ports->connect(*port, *outside_port.transport));
        else
            port->other_end_is_gone = true;
        parked_ports->m_ports.append(move(port));
    }
    return parked_ports;
}

NonnullOwnPtr<ParkedPorts> ParkedPorts::create(Vector<StoredPort> const& stored_ports)
{
    auto parked_ports = adopt_own(*new ParkedPorts({}));
    for (auto const& stored_port : stored_ports) {
        auto port = adopt_own(*new Port {
            .owner = *parked_ports,
            .number = stored_port.number,
            .link = stored_port.link,
            .other_end_is_gone = stored_port.link == 0,
            .has_everything = stored_port.link != 0,
        });
        for (auto const& message : stored_port.messages) {
            IPC::MessageDataType data;
            data.append(message.data(), message.size());
            parked_ports->add(*port, Web::HTML::TransferDataEncoder { IPC::MessageBuffer { move(data), {} } });
        }
        parked_ports->m_ports.append(move(port));
    }
    return parked_ports;
}

Optional<Vector<StoredPort>> ParkedPorts::to_store() const
{
    Vector<StoredPort> stored_ports;
    for (auto const& port : m_ports) {
        if (!port->other_end_is_gone && !port->has_everything)
            return {};
        StoredPort stored_port { .number = port->number, .link = port->other_end_is_gone ? 0 : port->link, .messages = {} };
        for (auto const& message : port->messages) {
            if (!message.buffer().attachments().is_empty())
                return {};
            stored_port.messages.append(MUST(ByteBuffer::copy(message.buffer().data().span())));
        }
        stored_ports.append(move(stored_port));
    }
    return stored_ports;
}

ParkedPorts::ParkedPorts(Function<void()> on_too_much)
    : m_on_too_much(move(on_too_much))
{
    all().append(this);
}

ParkedPorts::~ParkedPorts()
{
    all().remove_first_matching([&](auto* other) { return other == this; });
}

Vector<StoredPort> ParkedPorts::to_store_without_what_no_later_run_has() const
{
    Vector<StoredPort> stored_ports;
    for (auto const& port : m_ports) {
        StoredPort stored_port { .number = port->number, .link = port->other_end_is_gone || !port->has_everything ? 0 : port->link, .messages = {} };
        for (auto const& message : port->messages) {
            if (message.buffer().attachments().is_empty())
                stored_port.messages.append(MUST(ByteBuffer::copy(message.buffer().data().span())));
        }
        stored_ports.append(move(stored_port));
    }
    return stored_ports;
}

ErrorOr<void> ParkedPorts::connect(Port& port, IPC::TransportHandle const& handle)
{
    port.transport = TRY(handle.create_transport());
    port.has_everything = false;
    port.transport->set_up_read_hook([this, &port] { read(port); });
    return {};
}

void ParkedPorts::read(Port& port)
{
    auto should_shut_down = port.transport->read_as_many_messages_as_possible_without_blocking([&](IPC::Transport::Message&& message) {
        if (message.bytes.bytes() == last_message()) {
            port.has_everything = true;
            return;
        }
        IPC::MessageDataType data;
        data.append(message.bytes.bytes().data(), message.bytes.bytes().size());
        Vector<IPC::Attachment> attachments;
        while (!message.attachments.is_empty())
            attachments.append(message.attachments.dequeue());
        add(port, Web::HTML::TransferDataEncoder { IPC::MessageBuffer { move(data), move(attachments) } });
    });
    if (should_shut_down == IPC::Transport::ShouldShutdown::Yes)
        port.other_end_is_gone = true;
}

void ParkedPorts::add(Port& port, Web::HTML::TransferDataEncoder message)
{
    auto has_room = m_room.add(message.buffer().data().size(), message.buffer().attachments().size());
    port.messages.append(move(message));
    if (m_on_half_full && m_room.is_half_full())
        m_on_half_full();

    if (m_has_too_much || has_room)
        return;
    m_has_too_much = true;
    // NB: This can be inside of the read hook of a transport, which goes with the ports.
    Core::deferred_invoke([weak_this = make_weak_ptr()] {
        // NB: It lets go of the ports.
        if (auto on_too_much = weak_this ? move(weak_this->m_on_too_much) : nullptr)
            on_too_much();
    });
}

bool ParkedPorts::have_all_other_ends()
{
    for (auto& port : m_ports) {
        if (port->transport)
            read(*port);
        if (port->other_end_is_gone)
            continue;
        if (auto* other = other_end_of(*port); !other || !other->transport)
            return false;
    }
    return true;
}

void ParkedPorts::close_channels_to_awake_ends()
{
    for (auto& port : m_ports) {
        if (port->other_end_is_gone || other_end_of(*port))
            continue;
        port->other_end_is_gone = true;
        port->transport = nullptr;
    }
}

ErrorOr<void> ParkedPorts::let_go_of_transports()
{
    static bool s_did_one_get_lost = false;
    auto deadline = MonotonicTime::now() + (s_did_one_get_lost ? time_for_last_message_after_one_got_lost : time_for_last_message);
    auto send_last_message = [](Port& port) -> ErrorOr<void> {
        IPC::MessageDataType data;
        data.append(last_message().data(), last_message().size());
        Vector<IPC::Attachment> no_attachments;
        return port.transport->post_message(move(data), no_attachments);
    };
    auto wait_for_last_message = [&](Port& port) -> ErrorOr<void> {
        for (;;) {
            port.owner.read(port);
            if (port.has_everything)
                return {};
            if (port.other_end_is_gone || MonotonicTime::now() >= deadline) {
                s_did_one_get_lost = true;
                return Error::from_string_literal("The other end of a parked port does not answer");
            }
            port.transport->wait_until_readable(deadline);
        }
    };
    for (auto& port : m_ports) {
        if (port->other_end_is_gone || !port->transport)
            continue;
        auto* other = other_end_of(*port);
        if (!other || !other->transport)
            return Error::from_string_literal("The other end of a parked port is not parked");
        TRY(send_last_message(*port));
        TRY(send_last_message(*other));
        TRY(wait_for_last_message(*port));
        TRY(wait_for_last_message(*other));
        port->transport = nullptr;
        other->transport = nullptr;
    }
    return {};
}

Vector<u64> ParkedPorts::numbers() const
{
    Vector<u64> numbers;
    for (auto const& port : m_ports)
        numbers.append(port->number);
    return numbers;
}

ErrorOr<Vector<Web::OutsidePort>> ParkedPorts::take()
{
    Vector<Web::OutsidePort> outside_ports;
    for (auto& port : m_ports) {
        Optional<IPC::TransportHandle> transport;
        if (port->transport && !port->other_end_is_gone) {
            // NB: Whole messages that have arrived stay here, and the next owner gets everything newer.
            transport = TRY(port->transport->release_for_transfer());
            read(*port);
        } else if (auto* other = port->has_everything ? other_end_of(*port) : nullptr) {
            auto handles = TRY(IPC::TransportHandle::create_pair());
            TRY(other->owner.connect(*other, handles.first));
            transport = move(handles.second);
        }
        outside_ports.append({ .number = port->number, .link = transport.has_value() ? port->link : 0, .messages = move(port->messages), .transport = move(transport) });
    }
    m_ports.clear();
    return outside_ports;
}

}
