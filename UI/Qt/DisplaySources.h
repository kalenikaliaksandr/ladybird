/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

#pragma once

#include <AK/String.h>
#include <AK/Types.h>
#include <AK/Vector.h>
#include <LibScreenCapture/ScreenCaptureTypes.h>

namespace Ladybird {

// A monitor or a window that the browser's own picker offers to share, by the platform's handle of it, such as an
// HMONITOR or an HWND on Windows, and by what the user knows it as.
struct DisplaySource {
    ScreenCapture::SurfaceKind kind { ScreenCapture::SurfaceKind::Monitor };
    u64 native_handle { 0 };
    String label;
};

// The monitors and then the windows that the user may share, of the kinds that the options offer, which is none on a
// platform whose ScreenCaptureServer has the user select in the system's picker instead. Windows that belong to another
// window, such as the browser's own popups and its picker, are left out.
Vector<DisplaySource> list_display_sources(ScreenCapture::SelectionOptions);

}
