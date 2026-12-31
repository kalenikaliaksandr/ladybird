/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

#pragma once

#include <AK/ByteString.h>
#include <AK/Noncopyable.h>
#include <AK/NonnullOwnPtr.h>
#include <AK/Optional.h>
#include <AK/RefCounted.h>
#include <AK/RefPtr.h>
#include <AK/String.h>
#include <AK/Utf16String.h>
#include <AK/Vector.h>
#include <AK/kmalloc.h>
#include <LibHTTP/Header.h>
#include <LibHTTP/HeaderList.h>
#include <LibIPC/File.h>
#include <LibWebCommon/Page/SavedPage.h>
#include <LibWebView/Export.h>

namespace WebView {

// The data that a page shares with others of its origin, as it was at one moment. A page that comes back to other data
// could write its older copy over it, so it doesn't.
struct SharedDataState {
    String indexed_db;
    String local_storage;

    bool operator==(SharedDataState const&) const = default;
};

// What the Hub knows of a page that was saved to a file. The file is the work of a renderer, so everything that gives
// the page rights is here and not in there.
struct SavedPage final : public RefCounted<SavedPage> {
    // Of its files in the store.
    ByteString name;
    Web::SavedPageKey key;

    // The history entry that the page is of, by its navigation API ID, which no other entry has had or gets.
    Utf16String history_entry_id;
    // The response that its document came with, from which the origin and the policies follow.
    u16 response_status { 200 };
    Vector<HTTP::Header> response_headers;
    bool is_controlled_by_service_worker { false };

    // Whose shared data the page uses.
    String storage_key;
    Optional<SharedDataState> shared_data;

    bool was_visible { false };
    bool had_system_focus { false };
    bool had_user_edits { false };

    // Leaves out the headers that did their work when the page was loaded, or that say how the response came.
    static Vector<HTTP::Header> headers_to_keep(HTTP::HeaderList const&);
};

// The files of saved pages.
class WEBVIEW_API SavedPageStore {
    AK_MAKE_NONCOPYABLE(SavedPageStore);
    AK_MAKE_NONMOVABLE(SavedPageStore);

public:
    AK_ALLOC_WITH_KMALLOC;

    // The directory goes with the store.
    static ErrorOr<NonnullOwnPtr<SavedPageStore>> create_temporary(ByteString directory);
    ~SavedPageStore();

    static Web::SavedPageBuild const& build();

    // Makes a page with a new file and a new key.
    struct NewPage {
        NonnullRefPtr<SavedPage> page;
        IPC::File file;
    };
    ErrorOr<NewPage> create_page();
    ErrorOr<IPC::File> open_page(SavedPage const&) const;
    void remove_page(SavedPage const&);

private:
    explicit SavedPageStore(ByteString directory);
    ByteString path_of(SavedPage const&) const;

    ByteString m_directory;
};

}
