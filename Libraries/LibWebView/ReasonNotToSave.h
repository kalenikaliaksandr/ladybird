/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

#pragma once

#include <AK/AllOf.h>
#include <AK/ByteString.h>
#include <AK/Span.h>
#include <AK/StringBuilder.h>
#include <AK/StringView.h>

namespace WebView {

// What keeps the page of a tab from being saved, as far as the browser process knows.
struct ReasonNotToSave {
    // Whether it is gone a little later as a rule, so that another try is worth it.
    enum class Passes : bool {
        No,
        Yes,
    };

    StringView name;
    Passes passes { Passes::No };
};

inline bool all_of_them_pass(ReadonlySpan<ReasonNotToSave> reasons)
{
    return all_of(reasons, [](auto const& reason) { return reason.passes == ReasonNotToSave::Passes::Yes; });
}

inline ByteString names_of(ReadonlySpan<ReasonNotToSave> reasons)
{
    StringBuilder builder;
    for (auto const& reason : reasons)
        builder.appendff("{}{}", builder.is_empty() ? ""sv : ", "sv, reason.name);
    return builder.to_byte_string();
}

}
