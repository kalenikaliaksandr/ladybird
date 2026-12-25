/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

#include <UI/Qt/Application.h>
#include <UI/Qt/BrowserWindow.h>
#include <UI/Qt/ExtensionWindow.h>
#include <UI/Qt/StringUtils.h>
#include <UI/Qt/WebContentView.h>

#include <QIcon>

namespace Ladybird {

ExtensionWindow::ExtensionWindow(QString extension_name, URL::URL const& url)
    : PageWindow(url, QIcon(":/Icons/ladybird.png"))
    , m_extension_name(AK::move(extension_name))
{
    // Nothing in the window would tell the user how to leave the full screen of a page.
    view().on_fullscreen_window = [this] {
        view().deny_fullscreen_window();
    };

    // What the page opens goes to a browser window, which comes to the front if the page opened it to be seen.
    view().on_open_new_view = [this](auto activate_tab, Web::HTML::WebViewHints const& hints, u64 view_id) {
        if (hints.popup) {
            BrowserWindow::open_popup_window(hints, WebView::IsPrivate::No, view_id, *screen());
            return;
        }
        Application::the().open_view_in_new_tab(view_id, view().view_id(), WebView::IsPrivate::No, activate_tab);
        if (auto* new_view = RemoteView::find(view_id); new_view && new_view->on_activate_tab_and_window && activate_tab == Web::HTML::ActivateTab::Yes)
            new_view->on_activate_tab_and_window();
    };

    update_title();
    Application::the().add_extension_window_actions(*this);
}

// The title names the extension as the Hub knows it, so that its page cannot pass as part of the browser.
QString ExtensionWindow::title_for_page(QString const& page_title) const
{
    return page_title.isEmpty() ? m_extension_name : QStringLiteral("%1 - %2").arg(page_title, m_extension_name);
}

// The extension goes by its name here too, as its host is an identifier that the user does not know.
QString ExtensionWindow::name_of_pointer_lock_host(QString const& host) const
{
    return host == qstring_from_ak_string(home_url().serialized_host()) ? m_extension_name : host;
}

}
