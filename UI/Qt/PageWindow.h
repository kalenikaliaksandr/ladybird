/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

#pragma once

#include <AK/OwnPtr.h>
#include <AK/kmalloc.h>
#include <LibURL/URL.h>
#include <UI/Qt/HubWindow.h>

#include <QWidget>

class QIcon;
class QLabel;

namespace Ladybird {

class ExclusiveAccessToast;
class PageDialogs;
class PagePrompts;
class RemoteView;
class WebContentView;
class WindowScreenObserver;

// A window that shows nothing but a page, which has controls of its own.
class PageWindow
    : public QWidget
    , public HubWindow {
public:
    AK_ALLOC_WITH_KMALLOC;

    virtual ~PageWindow() override;

    // The window that shows the view, if it shows nothing but a page.
    static PageWindow* find(RemoteView const&);

    WebContentView& view() const { return *m_view; }

    // ^HubWindow
    virtual void request_close_preflight(Function<void(bool approved)> on_complete) override;
    virtual void cancel_window_close_preflight() override;
    virtual bool is_window_close_approved() const override { return m_close_approved && !m_is_deciding_on_downloads; }

protected:
    // Without a view of the Hub to show, the window makes one of its own.
    PageWindow(URL::URL const& home_url, QIcon const&, Optional<u64> hub_view_id = {});

    virtual QString title_for_page(QString const& page_title) const = 0;
    // Who the user is told has locked the pointer.
    virtual QString name_of_pointer_lock_host(QString const& host) const { return host; }

    URL::URL const& home_url() const { return m_home_url; }
    void update_title();
    // The Hub hears of the window from now on, starting with how it is now.
    void start_reporting_to_hub();

    virtual void changeEvent(QEvent*) override;

private:
    virtual bool event(QEvent*) override;
    virtual void closeEvent(QCloseEvent*) override;
    virtual void moveEvent(QMoveEvent*) override;
    virtual void resizeEvent(QResizeEvent*) override;

    void connect_view();
    void update_in_use_label();
    void report_to_hub();
    void update_pointer_lock_toast();
    void close_once_page_agrees();
    void ask_page_to_close();
    void finish_close_preflight(bool approved);

    URL::URL m_home_url;
    QLabel* m_site_label { nullptr };
    QLabel* m_in_use_label { nullptr };
    WebContentView* m_view { nullptr };
    PageDialogs* m_page_dialogs { nullptr };
    OwnPtr<PagePrompts> m_page_prompts;
    ExclusiveAccessToast* m_toast { nullptr };
    WindowScreenObserver* m_screen_observer { nullptr };
    // Set while the page is asked whether the window may close.
    Function<void(bool approved)> m_close_preflight_on_complete;
    u64 m_close_preflight_generation { 0 };
    bool m_has_shown_home { false };
    bool m_reports_to_hub { false };
    bool m_is_closing { false };
    bool m_close_approved { false };
    // Set while a close waits for the user to let the active downloads stop.
    bool m_is_deciding_on_downloads { false };
    bool m_page_is_closed { false };
};

}
