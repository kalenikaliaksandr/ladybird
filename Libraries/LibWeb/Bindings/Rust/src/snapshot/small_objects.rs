/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! Objects that are only values: URLs, rectangles, keys, trusted types, encoders and decoders.

use super::groups::{Group, NOTHING};
use super::interfaces::interface;

pub(super) const GROUP: Group = Group {
    kinds: &[
        interface::<crate::crypto::crypto_key::CryptoKey>(),
        interface::<crate::geometry::dom_rect::DOMRect>(),
        interface::<crate::geometry::dom_rect_read_only::DOMRectReadOnly>(),
        interface::<crate::encoding::text_decoder::TextDecoder>(),
        interface::<crate::encoding::text_encoder::TextEncoder>(),
        interface::<crate::trusted_types::trusted_html::TrustedHTML>(),
        interface::<crate::trusted_types::trusted_script::TrustedScript>(),
        interface::<crate::trusted_types::trusted_script_url::TrustedScriptURL>(),
        interface::<crate::trusted_types::trusted_type_policy::TrustedTypePolicy>(),
        interface::<crate::domurl::url::URL>(),
        interface::<crate::domurl::url_search_params::URLSearchParams>(),
    ],
    ..NOTHING
};
