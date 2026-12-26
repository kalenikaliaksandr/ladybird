/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

#include <LibWebView/Settings.h>
#include <UI/Qt/AppWindow.h>
#include <UI/Qt/Application.h>
#include <UI/Qt/StringUtils.h>
#include <UI/Qt/WebContentView.h>

#include <QEvent>
#include <QGuiApplication>
#include <QIcon>
#include <QMenu>
#include <QToolButton>
#include <QVBoxLayout>

namespace Ladybird {

static QIcon app_icon()
{
    return QIcon::fromTheme(QGuiApplication::desktopFileName(), QIcon(":/Icons/ladybird.png"));
}

AppWindow::AppWindow(URL::URL const& home_url, Optional<u64> hub_view_id)
    : PageWindow(home_url, app_icon(), hub_view_id)
{
    auto* debug_menu = Application::the().debug_menu();
    m_debug_menu_button = new QToolButton(this);
    m_debug_menu_button->setText("Debug");
    m_debug_menu_button->setMenu(debug_menu);
    m_debug_menu_button->setPopupMode(QToolButton::InstantPopup);
    m_debug_menu_button->setAutoRaise(true);
    m_debug_menu_button->setFocusPolicy(Qt::NoFocus);
    static_cast<QVBoxLayout*>(layout())->insertWidget(0, m_debug_menu_button, 0, Qt::AlignLeft);
    QObject::connect(debug_menu->menuAction(), &QAction::changed, this, [this] { update_debug_menu_button(); });
    update_debug_menu_button();

    view().on_fullscreen_window = [this] {
        m_page_is_fullscreen = true;
        update_debug_menu_button();
        m_state_before_fullscreen = windowState();
        if (isFullScreen())
            view().set_is_fullscreen(Web::ViewportIsFullscreen::Yes);
        else
            showFullScreen();
    };
    view().on_exit_fullscreen_window = [this] {
        leave_fullscreen();
    };
    view().on_open_new_view = [this](auto, Web::HTML::WebViewHints const& hints, u64 view_id) {
        open_for_page(*this, view_id, hints);
    };
    update_title();
}

AppWindow& AppWindow::open(URL::URL const& url)
{
    auto* window = new AppWindow(url);
    auto const& size = Application::settings().window_settings().size;
    window->resize(size.width(), size.height());
    window->show();
    window->bring_to_front();
    window->view().load(url);
    return *window;
}

AppWindow& AppWindow::open_for_page(AppWindow const& opener, u64 hub_view_id, Web::HTML::WebViewHints const& hints)
{
    auto* window = new AppWindow(opener.home_url(), hub_view_id);
    window->resize(opener.size());
    window->set_window_rect(hints.screen_x, hints.screen_y, hints.width, hints.height);
    window->show();
    window->bring_to_front();
    return *window;
}

QString AppWindow::title_for_page(QString const& page_title) const
{
    return page_title.isEmpty() ? qstring_from_ak_string(home_url().serialized_host()) : page_title;
}

void AppWindow::leave_fullscreen()
{
    if (!m_page_is_fullscreen)
        return;
    m_page_is_fullscreen = false;
    update_debug_menu_button();
    view().set_is_fullscreen(Web::ViewportIsFullscreen::No);
    setWindowState(m_state_before_fullscreen);
}

void AppWindow::update_debug_menu_button()
{
    m_debug_menu_button->setVisible(m_debug_menu_button->menu()->menuAction()->isVisible() && !m_page_is_fullscreen);
}

void AppWindow::changeEvent(QEvent* event)
{
    if (event->type() == QEvent::WindowStateChange && m_page_is_fullscreen) {
        if (isFullScreen()) {
            view().set_is_fullscreen(Web::ViewportIsFullscreen::Yes);
        } else {
            // The window system took the window out of full screen, so the page has to leave it as well.
            m_page_is_fullscreen = false;
            update_debug_menu_button();
            view().exit_fullscreen();
            view().set_is_fullscreen(Web::ViewportIsFullscreen::No);
        }
    }
    PageWindow::changeEvent(event);
}

}
