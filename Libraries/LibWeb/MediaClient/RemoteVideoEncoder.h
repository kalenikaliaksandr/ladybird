/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

#pragma once

#include <AK/Noncopyable.h>
#include <AK/NonnullOwnPtr.h>
#include <LibMediaCodecs/CodecID.h>
#include <LibWeb/MediaClient/Forward.h>

namespace MediaClient {

class RemoteVideoEncoder {
    AK_MAKE_NONCOPYABLE(RemoteVideoEncoder);
    AK_MAKE_NONMOVABLE(RemoteVideoEncoder);
    AK_ALLOC_WITH_KMALLOC;

public:
    static NonnullOwnPtr<RemoteVideoEncoder> create(RemoteLivePictureSource const&, u64 encoder_id, Media::CodecID);
    ~RemoteVideoEncoder();

private:
    explicit RemoteVideoEncoder(RustFFI::RemoteVideoEncoder const*);

    RustFFI::RemoteVideoEncoder const* m_encoder;
};

}
