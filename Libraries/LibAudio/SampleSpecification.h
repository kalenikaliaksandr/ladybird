/*
 * Copyright (c) 2025, Gregory Bertilson <gregory@ladybird.org>
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

#pragma once

#include <LibAudio/ChannelMap.h>

namespace Audio {

class SampleSpecification {
public:
    SampleSpecification() = default;

    SampleSpecification(u32 sample_rate, ChannelMap channel_map)
        : m_sample_rate(sample_rate)
        , m_channel_map(channel_map)
    {
    }

    bool is_valid() const
    {
        return m_sample_rate > 0 && m_channel_map.channel_count() > 0;
    }

    u32 sample_rate() const { return m_sample_rate; }
    ChannelMap const& channel_map() const { return m_channel_map; }
    u8 channel_count() const { return channel_map().channel_count(); }

    [[nodiscard]] constexpr bool operator==(SampleSpecification const& other) const
    {
        return sample_rate() == other.sample_rate() && channel_map() == other.channel_map();
    }

private:
    static constexpr void assert_layout_matches_libaudio_rust()
    {
        static_assert(sizeof(SampleSpecification) == 28);
        static_assert(alignof(SampleSpecification) == 4);
        static_assert(offsetof(SampleSpecification, m_sample_rate) == 0);
        static_assert(offsetof(SampleSpecification, m_channel_map) == 4);
    }

    u32 m_sample_rate { 0 };
    ChannelMap m_channel_map;
};

}
