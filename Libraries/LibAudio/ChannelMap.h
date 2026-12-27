/*
 * Copyright (c) 2025, Gregory Bertilson <gregory@ladybird.org>
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

#pragma once

#include <AK/Assertions.h>
#include <AK/StdLibExtras.h>
#include <AK/TypedTransfer.h>
#include <AK/Types.h>
#include <AK/Vector.h>

namespace Audio {

enum class Channel : u8 {
    Unknown,
    FrontLeft,
    FrontRight,
    FrontCenter,
    LowFrequency,
    BackLeft,
    BackRight,
    FrontLeftOfCenter,
    FrontRightOfCenter,
    BackCenter,
    SideLeft,
    SideRight,
    TopCenter,
    TopFrontLeft,
    TopFrontCenter,
    TopFrontRight,
    TopBackLeft,
    TopBackCenter,
    TopBackRight,
    TopSideLeft,
    TopSideRight,
    Count,
};

class ChannelMap {
public:
    static constexpr ChannelMap invalid()
    {
        return ChannelMap();
    }

    static constexpr ChannelMap mono()
    {
        return ChannelMap(Channel::FrontCenter);
    }

    static constexpr ChannelMap stereo()
    {
        return ChannelMap(Channel::FrontLeft, Channel::FrontRight);
    }

    static constexpr ChannelMap surround_3_0()
    {
        return ChannelMap(Channel::FrontLeft, Channel::FrontRight, Channel::FrontCenter);
    }

    static constexpr ChannelMap quadrophonic()
    {
        return ChannelMap(
            Channel::FrontLeft,
            Channel::FrontRight,
            Channel::BackLeft,
            Channel::BackRight);
    }

    static constexpr ChannelMap surround_5_1()
    {
        return ChannelMap(
            Channel::FrontLeft,
            Channel::FrontRight,
            Channel::FrontCenter,
            Channel::LowFrequency,
            Channel::BackLeft,
            Channel::BackRight);
    }

    static constexpr ChannelMap surround_5_0()
    {
        return ChannelMap(
            Channel::FrontLeft,
            Channel::FrontRight,
            Channel::FrontCenter,
            Channel::SideLeft,
            Channel::SideRight);
    }

    static constexpr ChannelMap surround_6_1()
    {
        return ChannelMap(
            Channel::FrontLeft,
            Channel::FrontRight,
            Channel::FrontCenter,
            Channel::LowFrequency,
            Channel::BackCenter,
            Channel::SideLeft,
            Channel::SideRight);
    }

    static constexpr ChannelMap surround_7_1()
    {
        return ChannelMap(
            Channel::FrontLeft,
            Channel::FrontRight,
            Channel::FrontCenter,
            Channel::LowFrequency,
            Channel::BackLeft,
            Channel::BackRight,
            Channel::SideLeft,
            Channel::SideRight);
    }

    // The speakers a stream's channels are taken to be for when nothing says, or invalid for a count with no default.
    static constexpr ChannelMap default_for_channel_count(size_t channel_count)
    {
        switch (channel_count) {
        case 1:
            return mono();
        case 2:
            return stereo();
        case 3:
            return surround_3_0();
        case 4:
            return quadrophonic();
        case 5:
            return surround_5_0();
        case 6:
            return surround_5_1();
        case 7:
            return surround_6_1();
        case 8:
            return surround_7_1();
        default:
            return invalid();
        }
    }

    template<typename... Channels>
    requires(IsSame<Channels, Channel> && ...)
    constexpr ChannelMap(Channels... channels)
        : m_channel_count(sizeof...(channels) / sizeof(Channel))
        , m_channels(channels...)
    {
    }

    template<size_t VecCapacity>
    ChannelMap(Vector<Channel, VecCapacity> const& channels)
        : ChannelMap(channels.span())
    {
    }

    ChannelMap(ReadonlySpan<Channel> channels)
        : m_channel_count(channels.size())
    {
        VERIFY(channels.size() <= capacity());
        AK::TypedTransfer<Channel>::copy(m_channels, channels.data(), channels.size());
    }

    bool is_valid() const { return m_channel_count > 0; }

    u8 channel_count() const { return m_channel_count; }
    Channel channel_at(u8 index) const
    {
        VERIFY(index < channel_count());
        return m_channels[index];
    }

    static constexpr size_t capacity() { return sizeof(m_channels) / sizeof(*m_channels); }

    [[nodiscard]] constexpr bool operator==(ChannelMap const& other) const
    {
        if (channel_count() != other.channel_count())
            return false;
        for (u8 i = 0; i < channel_count(); i++) {
            if (channel_at(i) != other.channel_at(i))
                return false;
        }
        return true;
    }

private:
    static constexpr void assert_layout_matches_libaudio_rust()
    {
        static_assert(sizeof(ChannelMap) == 22);
        static_assert(alignof(ChannelMap) == 1);
        static_assert(offsetof(ChannelMap, m_channel_count) == 0);
        static_assert(offsetof(ChannelMap, m_channels) == 1);
    }

    u8 m_channel_count { 0 };
    Channel m_channels[to_underlying(Channel::Count)] {};
};

}
