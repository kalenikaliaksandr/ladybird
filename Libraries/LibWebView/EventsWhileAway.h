/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

#pragma once

#include <AK/ByteBuffer.h>
#include <AK/Error.h>
#include <AK/NonnullRefPtr.h>
#include <AK/RefCounted.h>
#include <AK/RefPtr.h>
#include <AK/String.h>
#include <AK/Types.h>
#include <AK/Utf16FlyString.h>
#include <AK/Variant.h>
#include <AK/Vector.h>
#include <LibHTTP/Cookie/Cookie.h>
#include <LibURL/Origin.h>
#include <LibURL/URL.h>
#include <LibWebCommon/HTML/Scripting/EnvironmentId.h>
#include <LibWebCommon/HTML/SerializationRecords.h>
#include <LibWebCommon/ServiceWorker/ServiceWorkerTypes.h>
#include <LibWebCommon/StorageAPI/StorageKey.h>
#include <LibWebView/StorageJar.h>

namespace WebView {

// How much waits for one page that is in a file. With more than that it is loaded again, instead of taking the memory now
// and going through all of it once the user comes back.
class RoomForWaitingMessages {
public:
    // Returns whether there was room for the message. An attachment is a descriptor that this process holds until then.
    bool add(size_t size, size_t attachment_count = 0);
    bool is_half_full() const;

private:
    size_t m_size { 0 };
    size_t m_attachment_count { 0 };
};

// What the others of its site did while a page was in a file, in the order in which it happened. The page hears of it once
// it is back, just as one does that only stood still.
class EventsWhileAway {
public:
    struct StorageChanged {
        StorageChange change;
        // As the document URL of whoever changed it, or the storage key.
        String url;
    };
    struct CookiesChanged {
        Vector<HTTP::Cookie::Cookie> cookies;
    };
    // NB: The page comes back in a process of its own, so nothing that agents of one process share can reach it.
    struct BroadcastMessagePosted {
        Web::StorageAPI::StorageKey storage_key;
        Utf16FlyString channel_name;
        URL::Origin source_origin;
        // NB: Not an IPC::MessageDataType, which takes a kilobyte for the smallest message.
        ByteBuffer serialized_message;
    };
    // The ports, Blobs and buffers of a message to one page, which gets them once. No later run can have them.
    struct HandedOver final : public RefCounted<HandedOver> {
        // Null if the message has none.
        static RefPtr<HandedOver> take_from(Web::HTML::SerializedTransferRecord&);
        void give_to(Web::HTML::SerializedTransferRecord&);
        bool is_given_away() const { return transfer_data_holders.is_empty() && shared_buffers.is_empty() && shared_blob_bytes.is_empty(); }
        size_t size() const;
        size_t attachment_count() const;

        Vector<Web::HTML::TransferDataEncoder> transfer_data_holders;
        Vector<Core::AnonymousBuffer> shared_buffers;
        Vector<Core::ImmutableBytes> shared_blob_bytes;
        Web::HTML::SharedStoreLifeline shared_store_lifeline;
    };
    struct ServiceWorkerMessagePosted {
        // The page's environment, which has the same ID once the page is back.
        Web::HTML::EnvironmentId client_id;
        Web::ServiceWorker::ServiceWorkerDescriptor source;
        URL::Origin origin;
        ByteBuffer serialized_message;
        RefPtr<HandedOver> handed_over;
    };
    // The frames and workers of a page have no environments while it is away, so nobody can say which of them the claim is
    // for until they are back.
    struct ServiceWorkerClaimedClients {
        // Of the service worker's registration.
        Web::StorageAPI::StorageKey storage_key;
        Optional<Utf16String> top_level_site;
        bool has_cross_site_ancestor { false };
        URL::URL scope_url;

        // Whether the page itself is one of them. It goes on with the service worker that it had before, if any, until it
        // hears of this.
        bool takes_page { false };
        Optional<URL::URL> scope_url_of_earlier_service_worker;
    };
    using Event = Variant<StorageChanged, CookiesChanged, BroadcastMessagePosted, ServiceWorkerMessagePosted, ServiceWorkerClaimedClients>;
    // Those with contents that only a process of the same build can read.
    using Message = Variant<CookiesChanged, BroadcastMessagePosted, ServiceWorkerMessagePosted, ServiceWorkerClaimedClients>;

    // All tabs of a site share the copies of what happened.
    struct SharedEvent final : public RefCounted<SharedEvent> {
        explicit SharedEvent(Event event)
            : event(move(event))
        {
        }

        Event const event;
    };
    static NonnullRefPtr<SharedEvent const> share(Event);
    static bool hands_something_over(Web::HTML::SerializedTransferRecord const&);

    // The form that goes between processes.
    static ErrorOr<ByteBuffer> encode(Message const&);
    static ErrorOr<Event> decode(ReadonlyBytes);

    void add(NonnullRefPtr<SharedEvent const>);
    // For a page that is worth any room, as it has what the user typed.
    void keep_all() { m_keeps_all = true; }
    bool are_complete() const { return m_are_complete; }
    // The other half of the room is for what happens until the page hears of these.
    bool take_half_of_the_room() const { return m_room.is_half_full(); }
    bool is_empty() const { return m_events.is_empty(); }

    Vector<NonnullRefPtr<SharedEvent const>> const& events() const { return m_events; }
    // The first of those that took the page.
    ServiceWorkerClaimedClients const* claim_of_page() const;

private:
    Vector<NonnullRefPtr<SharedEvent const>> m_events;
    RoomForWaitingMessages m_room;
    bool m_are_complete { true };
    bool m_keeps_all { false };
};

}
