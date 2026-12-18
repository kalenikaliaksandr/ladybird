/*
 * Copyright (c) 2026, Gregory Bertilson <gregory@ladybird.org>
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

#include <AK/Checked.h>
#include <LibMedia/FramePlaneLayout.h>
#include <LibMedia/Limits.h>

namespace Media {

static ErrorOr<size_t> checked_plane_size(Gfx::IntSize size, size_t component_size)
{
    Checked<size_t> plane_size = static_cast<size_t>(size.width());
    plane_size *= static_cast<size_t>(size.height());
    plane_size *= component_size;
    if (plane_size.has_overflow())
        return Error::from_string_literal("YUVData plane size overflow");
    return plane_size.value();
}

ErrorOr<FramePlaneSizes> frame_plane_sizes(Gfx::IntSize size, u8 bit_depth, Subsampling subsampling)
{
    if (size.is_empty())
        return Error::from_string_literal("YUVData size is empty");
    if (bit_depth == 0 || bit_depth > 12)
        return Error::from_string_literal("Invalid YUVData bit depth");

    auto component_size = bit_depth <= 8 ? 1 : 2;
    auto y_buffer_size = TRY(checked_plane_size(size, component_size));
    auto uv_size = subsampling.subsampled_size(size);
    auto uv_buffer_size = TRY(checked_plane_size(uv_size, component_size));

    Checked<size_t> total_size = y_buffer_size;
    total_size += uv_buffer_size;
    total_size += uv_buffer_size;
    if (total_size.has_overflow())
        return Error::from_string_literal("YUVData total size overflow");

    return FramePlaneSizes {
        .y = y_buffer_size,
        .u = uv_buffer_size,
        .v = uv_buffer_size,
        .total = total_size.value(),
    };
}

ErrorOr<FramePlaneLayout> frame_plane_layout(Gfx::IntSize size, u8 bit_depth, Subsampling subsampling, bool has_alpha)
{
    constexpr size_t PLANE_ALIGNMENT = 64;

    auto plane_sizes = TRY(frame_plane_sizes(size, bit_depth, subsampling));
    if (video_frame_exceeds_limits(size.width(), size.height()))
        return Error::from_string_literal("Video frame is larger than the frame size limit");

    auto u_offset = align_up_to(plane_sizes.y, PLANE_ALIGNMENT);
    auto v_offset = align_up_to(u_offset + plane_sizes.u, PLANE_ALIGNMENT);
    Checked<size_t> checked_total_byte_count = v_offset;
    checked_total_byte_count += plane_sizes.v;
    size_t alpha_offset = 0;
    size_t alpha_size = 0;
    if (has_alpha && !checked_total_byte_count.has_overflow()) {
        alpha_offset = align_up_to(checked_total_byte_count.value(), PLANE_ALIGNMENT);
        alpha_size = plane_sizes.y;
        checked_total_byte_count = alpha_offset;
        checked_total_byte_count += alpha_size;
    }
    if (checked_total_byte_count.has_overflow())
        return Error::from_string_literal("Video frame plane layout overflows");

    return FramePlaneLayout {
        .y_size = plane_sizes.y,
        .u_offset = u_offset,
        .u_size = plane_sizes.u,
        .v_offset = v_offset,
        .v_size = plane_sizes.v,
        .alpha_offset = alpha_offset,
        .alpha_size = alpha_size,
        .total_byte_count = checked_total_byte_count.value(),
    };
}

}

bool ladybird_media_frame_plane_layout(i32 width, i32 height, u8 bit_depth, bool subsampling_x, bool subsampling_y, bool has_alpha, Media::FramePlaneLayout* layout)
{
    auto layout_or_error = Media::frame_plane_layout({ width, height }, bit_depth, { subsampling_x, subsampling_y }, has_alpha);
    if (layout_or_error.is_error())
        return false;
    *layout = layout_or_error.release_value();
    return true;
}
