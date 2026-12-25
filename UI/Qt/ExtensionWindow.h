/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

#pragma once

#include <UI/Qt/PageWindow.h>

namespace Ladybird {

// The window of a page that an extension opened with windows.create() as a popup, such as the logger of a content
// blocker. To extensions, it is a window with one tab.
class ExtensionWindow final : public PageWindow {
public:
    AK_ALLOC_WITH_KMALLOC;

    ExtensionWindow(QString extension_name, URL::URL const&);

    using PageWindow::start_reporting_to_hub;

private:
    virtual QString title_for_page(QString const& page_title) const override;
    virtual QString name_of_pointer_lock_host(QString const& host) const override;

    QString m_extension_name;
};

}
