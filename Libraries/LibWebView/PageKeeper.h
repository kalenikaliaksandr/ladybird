/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

#pragma once

#include <AK/Noncopyable.h>
#include <AK/Optional.h>
#include <AK/RefPtr.h>
#include <AK/StringView.h>
#include <AK/kmalloc.h>
#include <LibCore/Forward.h>
#include <LibWebCommon/HTML/CrossProcessId.h>
#include <LibWebCommon/HTML/SessionHistoryEntryDescriptor.h>
#include <LibWebCommon/Page/SavedPage.h>
#include <LibWebView/Export.h>
#include <LibWebView/Forward.h>
#include <LibWebView/SavedPages.h>

namespace WebView {

// Has a tab come back to a page that was saved to a file: the navigation that loads the document gets the file in place of
// a response from the network. If anything goes wrong on the way, the page is loaded again.
class WEBVIEW_API PageKeeper {
    AK_MAKE_NONCOPYABLE(PageKeeper);
    AK_MAKE_NONMOVABLE(PageKeeper);

public:
    AK_ALLOC_WITH_KMALLOC;

    explicit PageKeeper(ViewImplementation&);
    ~PageKeeper();

    // The page to load in place of the entry's document, if there is one. The page is on its way back from then on.
    struct PageToReturnTo {
        NonnullRefPtr<SavedPage const> page;
        Web::SavedPageToLoad to_load;
    };
    Optional<PageToReturnTo> take_page_of(Web::HTML::PendingSessionHistoryEntryDescriptor const&);
    void did_change_active_document();
    // Nothing of the page has run until this returns, and nothing does if it returns false.
    bool did_load_saved_page(Web::HTML::CrossProcessId document_id, bool is_loaded, StringView report);
    // Returns whether the tab has to load the page now, since the lost process was to bring it back.
    bool did_lose_process();

    // Whether the tab shows the document of a page that is on its way back.
    bool shows_returning_page() const;

private:
    void stop_returning();
    void fail_to_return();

    ViewImplementation& m_view;
    bool m_is_returning { false };
    bool m_loads_page_once_process_is_gone { false };
    RefPtr<Core::Timer> m_return_timer;
};

}
