/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

#include <AK/AtomicRefCounted.h>
#include <AK/ByteBuffer.h>
#include <AK/Mutex.h>
#include <AK/Optional.h>
#include <AK/ScopeGuard.h>
#include <LibCore/EventLoop.h>
#include <LibCore/File.h>
#include <LibCore/Notifier.h>
#include <LibCore/System.h>
#include <LibThreading/Thread.h>
#include <LibWebView/SavedPageReceiver.h>
#include <fcntl.h>

#if defined(AK_OS_WINDOWS)
#    include <AK/Windows.h>
#else
#    include <unistd.h>
#endif

namespace WebView {

static ErrorOr<void> sync_to_disk(Core::File& file)
{
#if defined(AK_OS_WINDOWS)
    if (!FlushFileBuffers(file.handle().native()))
        return Error::from_windows_error();
#else
#    if defined(AK_OS_MACOS)
    // NB: fsync() leaves the data in the cache of the drive there.
    if (fcntl(file.fd(), F_FULLFSYNC) == 0)
        return {};
#    endif
    if (fsync(file.fd()) < 0)
        return Error::from_syscall("fsync"sv, errno);
#endif
    return {};
}

// What the thread works with. It outlives the receiver by the moment that the thread needs to stop.
class SavedPageReceiver::Transfer final : public AtomicRefCounted<Transfer> {
public:
    Transfer(NonnullOwnPtr<Core::File> pipe, NonnullOwnPtr<Core::File> file, u64 limit_in_bytes, bool waits_for_disk)
        : m_pipe(move(pipe))
        , m_file(move(file))
        , m_limit_in_bytes(limit_in_bytes)
        , m_waits_for_disk(waits_for_disk)
    {
    }

    // Returns nothing if it was told to stop.
    Optional<ErrorOr<u64>> run()
    {
        ScopeGuard close_both = [&] {
            m_pipe = nullptr;
            m_file = nullptr;
        };
        Core::EventLoop event_loop;
        {
            MutexLocker locker(m_mutex);
            if (m_is_told_to_stop)
                return {};
            m_event_loop = Core::EventLoop::current_weak();
        }

        Optional<ErrorOr<u64>> size;
        auto notifier = Core::Notifier::construct(Core::Notifier::Kind::Pipe, m_pipe->handle(), Core::Notifier::Type::Read);
        notifier->on_activation = [&] {
            if (auto is_at_end = receive_some(); is_at_end.is_error())
                size = is_at_end.release_error();
            else if (is_at_end.value())
                size = m_size;
            else
                return;
            event_loop.quit(0);
        };
        event_loop.exec();
        return size;
    }

    void stop()
    {
        MutexLocker locker(m_mutex);
        m_is_told_to_stop = true;
        if (m_event_loop)
            m_event_loop->deferred_invoke([] { Core::EventLoop::current().quit(0); });
    }

    // Only for the thread that started this.
    SavedPageReceiver* receiver { nullptr };

private:
    // Returns whether that was the end.
    ErrorOr<bool> receive_some()
    {
        if (m_buffer.is_empty())
            m_buffer = TRY(ByteBuffer::create_uninitialized(256 * KiB));
        auto received = TRY(m_pipe->read_some(m_buffer));
        if (received.is_empty()) {
            if (m_waits_for_disk)
                TRY(sync_to_disk(*m_file));
            return true;
        }
        if (received.size() > m_limit_in_bytes - m_size)
            return Error::from_string_literal("TooLarge");
        TRY(m_file->write_until_depleted(received));
        m_size += received.size();
        return false;
    }

    OwnPtr<Core::File> m_pipe;
    OwnPtr<Core::File> m_file;
    ByteBuffer m_buffer;
    u64 m_limit_in_bytes { 0 };
    bool m_waits_for_disk { true };
    u64 m_size { 0 };

    Mutex m_mutex;
    RefPtr<Core::WeakEventLoopReference> m_event_loop;
    bool m_is_told_to_stop { false };
};

SavedPageReceiver::SavedPageReceiver(NonnullRefPtr<Transfer> transfer, OnDone on_done)
    : m_transfer(move(transfer))
    , m_on_done(move(on_done))
{
    m_transfer->receiver = this;
}

SavedPageReceiver::~SavedPageReceiver()
{
    m_transfer->receiver = nullptr;
    m_transfer->stop();
}

ErrorOr<SavedPageReceiver::Started> SavedPageReceiver::start(NonnullOwnPtr<Core::File> file, u64 limit_in_bytes, bool waits_for_disk, OnDone on_done)
{
    auto ends = TRY(Core::System::pipe2(O_CLOEXEC));
    auto end_for_renderer = IPC::File::adopt_handle(move(ends[1]));
    auto pipe = TRY(Core::File::adopt_handle(move(ends[0]), Core::File::OpenMode::Read));
    auto transfer = adopt_ref(*new Transfer(move(pipe), move(file), limit_in_bytes, waits_for_disk));
    auto receiver = adopt_own(*new SavedPageReceiver(transfer, move(on_done)));

    auto thread = Threading::Thread::construct("Saved page"sv, [transfer, event_loop = Core::EventLoop::current_weak()]() -> intptr_t {
        auto size = transfer->run();
        if (!size.has_value())
            return 0;
        event_loop->deferred_invoke([transfer, size = size.release_value()]() mutable {
            // NB: The callback may destroy the receiver.
            if (auto* receiver = transfer->receiver)
                exchange(receiver->m_on_done, nullptr)(move(size));
        });
        return 0;
    });
    TRY(thread->try_start());
    thread->detach();
    return Started { move(receiver), move(end_for_renderer) };
}

}
