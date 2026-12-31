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
static constexpr size_t maximum_attachment_count = 64;
// What a message takes besides its contents.
static constexpr size_t size_of_empty_message = sizeof(EventsWhileAway::Event);

bool RoomForWaitingMessages::add(size_t size, size_t attachment_count)
{
    m_size += size_of_empty_message + size;
    m_attachment_count += attachment_count;
    return m_size <= maximum_size_of_waiting_messages && m_attachment_count <= maximum_attachment_count;
}

bool RoomForWaitingMessages::is_half_full() const
{
    return m_size > maximum_size_of_waiting_messages / 2 || m_attachment_count > maximum_attachment_count / 2;
}

static size_t size_of(Optional<Utf16String> const& string)
{
    return string.has_value() ? string->length_in_code_units() * sizeof(char16_t) : 0;
}

bool EventsWhileAway::hands_something_over(Web::HTML::SerializedTransferRecord const& message)
{
    return !message.transfer_data_holders.is_empty() || !message.shared_buffers.is_empty() || !message.shared_blob_bytes.is_empty();
}

RefPtr<EventsWhileAway::HandedOver> EventsWhileAway::HandedOver::take_from(Web::HTML::SerializedTransferRecord& message)
{
    if (!hands_something_over(message))
        return nullptr;
    auto handed_over = make_ref_counted<HandedOver>();
    handed_over->transfer_data_holders = move(message.transfer_data_holders);
    handed_over->shared_buffers = move(message.shared_buffers);
    handed_over->shared_blob_bytes = move(message.shared_blob_bytes);
    handed_over->shared_store_lifeline = move(message.shared_store_lifeline);
    return handed_over;
}

void EventsWhileAway::HandedOver::give_to(Web::HTML::SerializedTransferRecord& message)
{
    message.transfer_data_holders = move(transfer_data_holders);
    message.shared_buffers = move(shared_buffers);
    message.shared_blob_bytes = move(shared_blob_bytes);
    message.shared_store_lifeline = move(shared_store_lifeline);
}

size_t EventsWhileAway::HandedOver::size() const
{
    size_t size = 0;
    for (auto const& holder : transfer_data_holders)
        size += holder.buffer().data().size();
    for (auto const& buffer : shared_buffers)
        size += buffer.size();
    for (auto const& bytes : shared_blob_bytes)
        size += bytes.size();
    return size;
}

// NB: Large bytes of a Blob are in shared memory as well.
size_t EventsWhileAway::HandedOver::attachment_count() const
{
    auto count = shared_buffers.size() + shared_blob_bytes.size() + (shared_store_lifeline.handle.is_valid() ? 1 : 0);
    for (auto const& holder : transfer_data_holders)
        count += holder.buffer().attachments().size();
    return count;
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
        [&](BroadcastMessagePosted const& message) { return m_room.add(message.serialized_message.size()); },
        [&](ServiceWorkerMessagePosted const& message) {
            if (!message.handed_over)
                return m_room.add(message.serialized_message.size());
            return m_room.add(message.serialized_message.size() + message.handed_over->size(), message.handed_over->attachment_count());
        });
    // NB: The page gets all items of an area as it comes back, so that it only misses the events of a reset.
    if (auto const* changed = event->event.get_pointer<StorageChanged>(); m_keeps_all && changed && changed->change.type == StorageChange::Type::Reset)
        return;
    if (has_room || m_keeps_all)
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
            if (posted.handed_over)
                return Error::from_string_literal("A service worker handed something over to it");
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
            .handed_over = nullptr,
        };
    }
    return Error::from_string_literal("A message of another kind");
}

}
