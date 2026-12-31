/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

#pragma once

#include <AK/Function.h>
#include <AK/HashMap.h>
#include <AK/JsonObject.h>
#include <AK/NonnullRefPtr.h>
#include <AK/RefCounted.h>
#include <AK/String.h>
#include <AK/Vector.h>
#include <LibCore/Forward.h>
#include <LibWebCommon/HTML/CrossProcessId.h>
#include <LibWebView/Forward.h>

namespace WebView {

// Says of every frame of a page what the process that has it could not save of it, how much of it is on the screen, and
// whom it exchanged messages with that another process has. This is for finding out what the pages of the web need.
// With LADYBIRD_DESCRIBE_FRAMES set, each page that is to be saved and can't be gets a line of JSON for each frame in the
// log, one that says whether all processes of the tab come to a common rest, and a last line that counts the frames.
class FrameReport final : public RefCounted<FrameReport> {
public:
    static bool is_on();
    // NB: The processes of the frames must not go before `on_done` is called.
    static void write_if_asked_for(CanonicalTraversable const&, Function<void()> on_done);

    struct Correspondent {
        Correspondent(CanonicalDocument const&);
        Correspondent(StringView kind_of_worker);

        // Of a document. Its navigable may show another one by now.
        Optional<Web::HTML::CrossProcessId> document;
        Optional<Web::HTML::CrossProcessId> navigable;
        String name;
    };
    // NB: Only call this if the report is on. Nothing is ever forgotten.
    static void note_message(Correspondent from, Correspondent to, Web::HTML::SerializedTransferRecord const&);
    static void note_port(Correspondent from, Correspondent to);

private:
    struct Frame {
        Web::HTML::CrossProcessId navigable;
        JsonObject description;
    };

    FrameReport(CanonicalTraversable const&, Function<void()> on_done);

    void describe(CanonicalNavigable const&, String const& path, String const& path_of_root);
    void ask_about_next_root(NonnullRefPtr<WebContentPage> const&);
    void note_answer(size_t index, StringView report);
    void write();
    void finish(String rests);

    static HashMap<Web::HTML::CrossProcessId, NonnullRefPtr<FrameReport>>& reports_under_way();

    Web::HTML::CrossProcessId m_traversable;
    WeakPtr<CanonicalTraversable> m_live_traversable;
    String m_url;
    Function<void()> m_on_done;
    Vector<Frame> m_frames;
    HashMap<Web::HTML::CrossProcessId, String> m_paths_of_documents;
    // The indices of the frames that each process has as the root of a tree of its own.
    HashMap<NonnullRefPtr<WebContentPage>, Vector<size_t>> m_roots_to_ask_about;
    size_t m_processes_left { 0 };
    RefPtr<Core::Timer> m_timer;
};

}
