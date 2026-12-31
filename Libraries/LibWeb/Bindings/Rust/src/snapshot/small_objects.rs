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
        interface::<crate::crypto::crypto_key::CryptoKey>("CryptoKey"),
        interface::<crate::geometry::dom_rect::DOMRect>("DOMRect"),
        interface::<crate::geometry::dom_rect_read_only::DOMRectReadOnly>("DOMRectReadOnly"),
        interface::<crate::encoding::text_decoder::TextDecoder>("TextDecoder"),
        interface::<crate::encoding::text_encoder::TextEncoder>("TextEncoder"),
        interface::<crate::trusted_types::trusted_html::TrustedHTML>("TrustedHTML"),
        interface::<crate::trusted_types::trusted_script::TrustedScript>("TrustedScript"),
        interface::<crate::trusted_types::trusted_script_url::TrustedScriptURL>("TrustedScriptURL"),
        interface::<crate::trusted_types::trusted_type_policy::TrustedTypePolicy>("TrustedTypePolicy"),
        interface::<crate::domurl::url::URL>("URL"),
        interface::<crate::domurl::url_search_params::URLSearchParams>("URLSearchParams"),
    ],
    ..NOTHING
};
