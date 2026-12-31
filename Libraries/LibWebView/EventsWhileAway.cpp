/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

#include <AK/MemoryStream.h>
#include <AK/Queue.h>
#include <LibIPC/Attachment.h>
#include <LibIPC/Decoder.h>
#include <LibIPC/Encoder.h>
#include <LibWebView/EventsWhileAway.h>

namespace WebView {

static constexpr size_t maximum_size_of_waiting_messages = 16 * MiB;
// What a message takes besides its contents.
static constexpr size_t size_of_empty_message = sizeof(EventsWhileAway::Event);

bool RoomForWaitingMessages::add(size_t size)
{
    m_size += size_of_empty_message + size;
    return m_size <= maximum_size_of_waiting_messages;
}

bool RoomForWaitingMessages::is_half_full() const
{
    return m_size > maximum_size_of_waiting_messages / 2;
}

static size_t size_of(Optional<Utf16String> const& string)
{
    return string.has_value() ? string->length_in_code_units() * sizeof(char16_t) : 0;
}

NonnullRefPtr<EventsWhileAway::SharedEvent const> EventsWhileAway::share(Event event)
{
    return make_ref_counted<SharedEvent>(move(event));
}

void EventsWhileAway::add(NonnullRefPtr<SharedEvent const> event)
{
    if (!m_are_complete)
        return;
    auto has_room = event->event.visit(
        [&](StorageChanged const& changed) {
            auto const& change = changed.change;
            // NB: Only somebody who knows what the area had before could tell what has changed.
            if (change.type == StorageChange::Type::Reset)
                return false;
            return m_room.add(size_of(change.key) + size_of(change.old_value) + size_of(change.new_value) + changed.url.bytes().size());
        },
        [&](CookiesChanged const& changed) {
            size_t size = 0;
            for (auto const& cookie : changed.cookies)
                size += sizeof(cookie) + cookie.name.bytes().size() + cookie.value.bytes().size();
            return m_room.add(size);
        },
        [&](auto const& message) { return m_room.add(message.serialized_message.size()); });
    if (has_room)
        return m_events.append(move(event));
    m_are_complete = false;
    m_events.clear();
}

enum class KindOfMessage : u8 {
    CookiesChanged,
    BroadcastMessagePosted,
    ServiceWorkerMessagePosted,
};

ErrorOr<ByteBuffer> EventsWhileAway::encode(Message const& message)
{
    IPC::MessageBuffer buffer;
    IPC::Encoder encoder { buffer };
    TRY(encoder.encode(message.visit(
        [](CookiesChanged const&) { return KindOfMessage::CookiesChanged; },
        [](BroadcastMessagePosted const&) { return KindOfMessage::BroadcastMessagePosted; },
        [](ServiceWorkerMessagePosted const&) { return KindOfMessage::ServiceWorkerMessagePosted; })));
    TRY(message.visit(
        [&](CookiesChanged const& changed) { return encoder.encode(changed.cookies); },
        [&](BroadcastMessagePosted const& posted) -> ErrorOr<void> {
            TRY(encoder.encode(posted.storage_key));
            TRY(encoder.encode(posted.channel_name));
            TRY(encoder.encode(posted.source_origin));
            return encoder.encode(posted.serialized_message);
        },
        [&](ServiceWorkerMessagePosted const& posted) -> ErrorOr<void> {
            TRY(encoder.encode(posted.client_id));
            TRY(encoder.encode(posted.source));
            TRY(encoder.encode(posted.origin));
            return encoder.encode(posted.serialized_message);
        }));
    return ByteBuffer::copy(buffer.data().span());
}

ErrorOr<EventsWhileAway::Event> EventsWhileAway::decode(ReadonlyBytes bytes)
{
    FixedMemoryStream stream { bytes };
    Queue<IPC::Attachment> attachments;
    IPC::Decoder decoder { stream, attachments };
    switch (TRY(decoder.decode<KindOfMessage>())) {
    case KindOfMessage::CookiesChanged:
        return CookiesChanged { TRY(decoder.decode<Vector<HTTP::Cookie::Cookie>>()) };
    case KindOfMessage::BroadcastMessagePosted:
        return BroadcastMessagePosted {
            .storage_key = TRY(decoder.decode<Web::StorageAPI::StorageKey>()),
            .channel_name = TRY(decoder.decode<Utf16FlyString>()),
            .source_origin = TRY(decoder.decode<URL::Origin>()),
            .serialized_message = TRY(decoder.decode<ByteBuffer>()),
        };
    case KindOfMessage::ServiceWorkerMessagePosted:
        return ServiceWorkerMessagePosted {
            .client_id = TRY(decoder.decode<Web::HTML::EnvironmentId>()),
            .source = TRY(decoder.decode<Web::ServiceWorker::ServiceWorkerDescriptor>()),
            .origin = TRY(decoder.decode<URL::Origin>()),
            .serialized_message = TRY(decoder.decode<ByteBuffer>()),
        };
    }
    return Error::from_string_literal("A message of another kind");
}

}
