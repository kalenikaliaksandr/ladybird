/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

#pragma once

#include <AK/NonnullRefPtr.h>
#include <AK/RefCounted.h>
#include <AK/WeakPtr.h>
#include <LibWebCommon/HTML/CrossProcessId.h>
#include <LibWebCommon/Page/SavedPage.h>
#include <LibWebView/Forward.h>

namespace WebView {

// What a navigation that is to bring a saved page back has of it. The page stays in its file until the renderer is given
// that, so it is still there if the navigation ends before.
// NB: Shared, since navigation params can be copied, and a file can't.
class WEBVIEW_API ReturningPage final : public RefCounted<ReturningPage> {
public:
    ReturningPage(PageKeeper&, NonnullRefPtr<SavedPage const>, Web::SavedPageToLoad);
    ~ReturningPage();

    SavedPage const& page() const { return m_page; }
    Web::SavedPageToLoad give_to_renderer(Web::HTML::CrossProcessId document_id);

private:
    WeakPtr<PageKeeper> m_keeper;
    NonnullRefPtr<SavedPage const> m_page;
    Web::SavedPageToLoad m_to_load;
};

}
