/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

/// The headers that say something about how the response came, or that did their work when the page was loaded. A header
/// that is not here goes into the file, such as the policies.
const HEADERS_THAT_ARE_DONE: &[&str] = &[
    "clear-site-data",
    "connection",
    "content-disposition",
    "content-encoding",
    "content-length",
    "keep-alive",
    "link",
    "location",
    "refresh",
    "set-cookie",
    "strict-transport-security",
    "transfer-encoding",
    "www-authenticate",
];

pub fn is_done(name: &[u8]) -> bool {
    HEADERS_THAT_ARE_DONE
        .iter()
        .any(|done| name.eq_ignore_ascii_case(done.as_bytes()))
}
