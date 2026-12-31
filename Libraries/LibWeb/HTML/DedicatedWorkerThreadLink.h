/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

#pragma once

#include <AK/AtomicRefCounted.h>
#include <AK/ByteBuffer.h>
#include <AK/Function.h>
#include <AK/Noncopyable.h>
#include <AK/NonnullRefPtr.h>
#include <AK/Optional.h>
#include <AK/StdLibExtras.h>
#include <AK/Vector.h>
#include <LibHTTP/Header.h>
#include <LibURL/URL.h>
#include <LibWeb/Export.h>
#include <LibWeb/Forward.h>
#include <LibWeb/WebRTC/EncodedFrame.h>
#include <LibWebCommon/HTML/SerializationRecords.h>

namespace Web::HTML {

// A share in the meeting of a worker with its owner while their page is saved or loaded. Defined in
// Bindings/Rust/src/snapshot/workers.rs.
class WEB_API PageSnapshotMeeting {
    AK_MAKE_NONCOPYABLE(PageSnapshotMeeting);

public:
    PageSnapshotMeeting() = default;
    explicit PageSnapshotMeeting(void* meeting)
        : m_meeting(meeting)
    {
    }
    PageSnapshotMeeting(PageSnapshotMeeting&& other)
        : m_meeting(exchange(other.m_meeting, nullptr))
    {
    }
    PageSnapshotMeeting& operator=(PageSnapshotMeeting&& other)
    {
        swap(m_meeting, other.m_meeting);
        return *this;
    }
    ~PageSnapshotMeeting();

    explicit operator bool() const { return m_meeting; }

    // These are called on the worker's thread.
    void say_that_worker_is_busy() const;
    // Returns false if the worker is to end now, as its owner is gone.
    bool rest_while_page_is_saved(WorkerGlobalScope&) const;

    struct SavedWorker {
        URL::URL url;
        u16 status { 0 };
        Vector<HTTP::Header> header_list;
        double unsafe_worker_creation_time { 0 };
        // Whether the registration that matches the URL has to give it a service worker again.
        bool has_own_controller { false };
    };
    SavedWorker saved_worker() const;
    // One with a file of its own needs its ports once it is loaded, or is not to go on if it gets none.
    bool load_saved_worker(WorkerGlobalScope&, Function<Optional<Vector<OutsidePort>>()> ask_for_outside_ports) const;
    // For the thread of a worker that was not loaded. Some of its objects may have no state, so its heap can't go away.
    [[noreturn]] static void stand_still_until_the_process_ends();

private:
    void* m_meeting { nullptr };
};

class DedicatedWorkerThreadLink : public AtomicRefCounted<DedicatedWorkerThreadLink> {
public:
    virtual ~DedicatedWorkerThreadLink() = default;

    virtual void terminate() = 0;

    virtual void call_to_rest_while_page_is_saved(PageSnapshotMeeting) = 0;

    virtual void rtc_transform_init(u64 transform_id, SerializedTransferRecord options_record) = 0;
    virtual void rtc_transform_teardown(u64 transform_id) = 0;
    // Called on any thread.
    virtual void rtc_transform_encoded_frame(u64 transform_id, WebRTC::EncodedFrame) = 0;
    // What the transform writes from here on goes to the sink on the worker's thread, rather than to the owner.
    virtual void rtc_transform_give_audio_to(u64 transform_id, NonnullRefPtr<WebRTC::TransformedAudioSink>) = 0;

    // Called on the render clock's thread.
    virtual void display_ticked() = 0;
    virtual void display_tick_was_refused() = 0;
};

}
