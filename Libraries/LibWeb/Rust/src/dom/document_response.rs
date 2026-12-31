/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

use core::cell::RefCell;
use std::rc::Rc;

use libhttp_rust::header_list::HeaderList;

use super::node_core::OptionalSharedField;

/// What a page snapshot needs of the response that a document was loaded from.
pub struct DocumentResponse {
    pub status: u16,
    pub header_list: Rc<RefCell<HeaderList>>,
}

pub type DocumentResponseField = OptionalSharedField<DocumentResponse>;
