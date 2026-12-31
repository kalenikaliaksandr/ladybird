/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

#pragma once

#include <AK/Error.h>
#include <AK/Function.h>
#include <AK/Noncopyable.h>
#include <AK/NonnullOwnPtr.h>
#include <AK/OwnPtr.h>
#include <AK/Vector.h>
#include <AK/Weakable.h>
#include <AK/kmalloc.h>
#include <LibIPC/Forward.h>
#include <LibWebCommon/Page/SavedPage.h>
#include <LibWebView/EventsWhileAway.h>
#include <LibWebView/Export.h>

namespace WebView {

// The ports of a page or a shared worker that is away, or stands still until it is. What the other ends send meanwhile waits
// here, as it would there. A channel both ends of which are here needs nothing but what waits, and gets a new transport once
// one of them is taken.
class WEBVIEW_API ParkedPorts : public Weakable<ParkedPorts> {
    AK_MAKE_NONCOPYABLE(ParkedPorts);
    AK_MAKE_NONMOVABLE(ParkedPorts);

public:
    AK_ALLOC_WITH_KMALLOC;

    // The callback runs once more waits than a page is worth, and may let go of the ports.
    static ErrorOr<NonnullOwnPtr<ParkedPorts>> create(Vector<Web::OutsidePort>, Function<void()> on_too_much);
    ~ParkedPorts();

    bool have_too_much() const { return m_has_too_much; }
    Vector<u64> numbers() const;
    // Gives them to the page again, with everything that came.
    ErrorOr<Vector<Web::OutsidePort>> take();

    // Whether every port whose other end is not gone has that parked as well.
    bool have_all_other_ends();
    // Does without the transports to the other ends, once all of them are parked. Fails halfway only if the system does.
    ErrorOr<void> let_go_of_transports();

private:
    struct Port {
        AK_ALLOC_WITH_KMALLOC;

        ParkedPorts& owner;
        u64 number { 0 };
        u64 link { 0 };
        Vector<Web::HTML::TransferDataEncoder> messages {};
        OwnPtr<IPC::Transport> transport {};
        bool other_end_is_gone { false };
        // Whether the other end is parked and everything that it sent is here, so that no transport is needed.
        bool has_everything { false };
    };

    explicit ParkedPorts(Function<void()> on_too_much);
    static Vector<ParkedPorts*>& all();
    static Port* other_end_of(Port const&);
    static bool are_both_ends_parked(u64 link);
    ErrorOr<void> connect(Port&, IPC::TransportHandle const&);
    void read(Port&);
    void add(Port&, Web::HTML::TransferDataEncoder);

    Vector<NonnullOwnPtr<Port>> m_ports;
    Function<void()> m_on_too_much;
    RoomForWaitingMessages m_room;
    size_t m_attachment_count { 0 };
    bool m_has_too_much { false };
};

}
