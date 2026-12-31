/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! The Compression Standard, https://compression.spec.whatwg.org/

pub(crate) mod compression_stream;
pub(crate) mod decompression_stream;

use libjs_rust::api::Value;

use crate::bindings::conversions::{BufferSource, BufferSourceRules, BufferSourceTypes, buffer_source_if};
use crate::bindings::world::BrandedCallContext;
use crate::bindings::{Exception, WebIdlResult};

/// The chunk as a BufferSource, or the TypeError that compressing or decompressing a chunk throws when it is not a
/// BufferSource type.
fn buffer_source_of_chunk(cx: &BrandedCallContext<'_>, chunk: Value) -> WebIdlResult<BufferSource> {
    let rules = BufferSourceRules {
        allow_shared: false,
        allow_resizable: false,
    };
    let types = BufferSourceTypes {
        array_buffer_type: Some(&rules),
        shared_array_buffer_type: None,
        array_buffer_view_type: Some(&rules),
    };
    let buffer_source = if chunk.is_object() {
        buffer_source_if(cx.vm(), chunk.as_object(), types)?
    } else {
        None
    };
    buffer_source.ok_or_else(|| Exception::type_error("Chunk is not a BufferSource type"))
}

/// Saves the context of a stream that was given no chunk yet, and is refused for `reason` once it was.
macro_rules! saved_by_its_format {
    ($context:ty, $reason:literal) => {
        impl $crate::snapshot::SnapshotField for $context {
            fn wire() -> $crate::snapshot::Wire {
                <$crate::compression::compression_stream::CompressionFormat as $crate::snapshot::SnapshotField>::wire()
            }

            fn write(&self, writer: &mut $crate::snapshot::Writer<'_>) {
                if self.is_in_use.get() {
                    writer.refuse($reason);
                }
                $crate::snapshot::SnapshotField::write(&self.format, writer);
            }

            fn read(
                loader: &mut $crate::snapshot::Loader<'_>,
                wire: &$crate::snapshot::Wire,
            ) -> Result<Self, $crate::snapshot::Refusal> {
                $crate::snapshot::SnapshotField::read(loader, wire).map(Self::new)
            }
        }
    };
}
pub(crate) use saved_by_its_format;
