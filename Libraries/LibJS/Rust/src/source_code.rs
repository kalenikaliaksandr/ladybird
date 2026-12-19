/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! The code a script, module or function was compiled from, which functions keep to compile themselves lazily and to
//! recover their [[SourceText]].

use std::rc::Rc;
use std::sync::Arc;

use ak::Utf16String;

use crate::source_text::SourceText;
use crate::utf16::Utf16View;

pub struct SourceCode {
    filename: Utf16String,
    code: Arc<SourceText>,
}

/// What the code of a source takes up, for a memory report.
pub struct SourceCodeMemory {
    pub length_in_code_units: usize,
    /// Whether the code holds its code units in 16 bits each, rather than in 8.
    pub is_wide: bool,
    /// The bytes that the code takes up right now: compressed while it is parked.
    pub bytes: usize,
    pub is_parked: bool,
    /// The same for sources that share their code.
    pub code_identity: usize,
}

impl SourceCode {
    pub fn create(filename: Utf16String, code: Utf16String) -> Rc<SourceCode> {
        Rc::new(Self {
            filename,
            code: SourceText::of(&code),
        })
    }

    /// Source code under `filename` that shares the code of `other`, parked or not.
    pub fn create_sharing_code(filename: Utf16String, other: &SourceCode) -> Rc<SourceCode> {
        Rc::new(Self {
            filename,
            code: Arc::clone(&other.code),
        })
    }

    pub fn filename(&self) -> &Utf16String {
        &self.filename
    }

    /// The code, which is decompressed first if nothing asked for it in a while (see [`SourceText`]).
    pub fn code(&self) -> Utf16String {
        self.code.get()
    }

    pub fn length_in_code_units(&self) -> usize {
        self.code.length_in_code_units()
    }

    pub fn memory(&self) -> SourceCodeMemory {
        let (bytes, is_parked) = self.code.memory_size_and_parked();
        SourceCodeMemory {
            length_in_code_units: self.code.length_in_code_units(),
            is_wide: self.code.is_wide(),
            bytes,
            is_parked,
            code_identity: Arc::as_ptr(&self.code) as usize,
        }
    }

    pub fn source_text_from_offsets(&self, start_offset: usize, length: usize) -> Utf16String {
        if length == 0 {
            return Utf16String::default();
        }

        assert!(start_offset <= usize::MAX - length);

        Utf16View::of_string(&self.code.get())
            .substring_view(start_offset, length)
            .to_utf16_string()
    }
}
