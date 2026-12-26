/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

#pragma once

#include <LibWebCommon/HTML/WebViewHints.h>
#include <UI/Qt/PageWindow.h>

class QToolButton;

namespace Ladybird {

// The window of a site that runs as an application of its own, with --app. It has none of the browser's shortcuts, so
// the page gets every key. The Debug menu is a button above the page, as a menu bar would take the Alt key.
class AppWindow final : public PageWindow {
public:
    AK_ALLOC_WITH_KMALLOC;

    explicit AppWindow(URL::URL const& home_url, Optional<u64> hub_view_id = {});

    static AppWindow& open(URL::URL const&);

private:
    static AppWindow& open_for_page(AppWindow const& opener, u64 hub_view_id, Web::HTML::WebViewHints const&);

    virtual QString title_for_page(QString const& page_title) const override;
    virtual void changeEvent(QEvent*) override;

    void leave_fullscreen();
    void update_debug_menu_button();

    QToolButton* m_debug_menu_button { nullptr };
    bool m_page_is_fullscreen { false };
    Qt::WindowStates m_state_before_fullscreen;
};

}
