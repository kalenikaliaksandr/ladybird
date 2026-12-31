/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

#pragma once

#include <AK/RefCounted.h>
#include <AK/Vector.h>
#include <LibHTTP/Header.h>
#include <LibWebCommon/Page/SavedPage.h>

namespace WebView {

// What the Hub knows of a page that was saved to a file. The file is the work of a renderer, so everything that gives
// the page rights is here and not in there.
struct SavedPage final : public RefCounted<SavedPage> {
    Web::SavedPageKey key;

    // The response that its document came with, from which the origin and the policies follow.
    u16 response_status { 200 };
    Vector<HTTP::Header> response_headers;
    bool is_controlled_by_service_worker { false };
};

}
