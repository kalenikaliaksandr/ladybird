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
#include <AK/NonnullRefPtr.h>
#include <AK/Types.h>
#include <AK/kmalloc.h>
#include <LibCore/Forward.h>
#include <LibIPC/File.h>
#include <LibWebView/Export.h>

namespace WebView {

// Takes the file of a page from the renderer that saves it, through a pipe, so that no renderer decides how much of the
// disk is used or has a file of the store in its hands.
class WEBVIEW_API SavedPageReceiver {
    AK_MAKE_NONCOPYABLE(SavedPageReceiver);
    AK_MAKE_NONMOVABLE(SavedPageReceiver);

public:
    AK_ALLOC_WITH_KMALLOC;

    // Gets the size of the file once all that came is written, and on the disk if that is waited for, or "TooLarge". The end
    // of the pipe says nothing about whether the page is whole, as it also comes when the renderer dies.
    using OnDone = Function<void(ErrorOr<u64>)>;

    struct Started {
        NonnullOwnPtr<SavedPageReceiver> receiver;
        IPC::File end_for_renderer;
    };
    static ErrorOr<Started> start(NonnullOwnPtr<Core::File>, u64 limit_in_bytes, bool waits_for_disk, OnDone);

    // Ends the writing, whatever the renderer does, without a call of on_done. Whoever owns the file removes it.
    ~SavedPageReceiver();

    // Nobody will use the file, but the renderer still has to get rid of the page. What comes from now on is only counted.
    void stop_writing();

private:
    class Transfer;

    SavedPageReceiver(NonnullRefPtr<Transfer>, OnDone);

    NonnullRefPtr<Transfer> m_transfer;
    OnDone m_on_done;
};

}
