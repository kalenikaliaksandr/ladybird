/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

use crate::kind::{AnyCell, Refusal};
use crate::stream::ByteReader;

/// The smallest cell and the size of a block of cells, see libgc_api::layout and Libraries/LibGC/HeapBlock.h.
const SMALLEST_CELL: usize = libgc_api::layout::MIN_CELL_SIZE;
const BLOCK_SIZE: usize = 16 * 1024;
const CELLS_PER_BLOCK: usize = BLOCK_SIZE / SMALLEST_CELL;

/// A cell in a file: which of the file's kinds it is of, and which of the cells of the kind it is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Reference {
    pub kind: u16,
    pub index: u32,
}

/// The two numbers of a reference, which may be of no cell of the file.
#[inline]
pub fn read_reference(input: &mut ByteReader<'_>) -> Result<(u32, u32), Refusal> {
    Ok((input.index()?, input.index()?))
}

/// The references of the cells that a walk met, by the address of the cell. Those of a block are next to each other, so
/// looking up the neighbors that cells mostly refer to stays in the cache.
#[derive(Default)]
pub struct Numbers {
    blocks: Vec<Option<Box<[Entry; CELLS_PER_BLOCK]>>>,
    /// The first block that a cell was in, which the others are counted from.
    first_block: Option<usize>,
}

/// The kind and one more than the index, so that zeros are no reference.
type Entry = (u16, u32);

impl Numbers {
    #[inline(always)]
    fn place(cell: AnyCell) -> (usize, usize) {
        let address = cell.addr().get();
        (address / BLOCK_SIZE, address % BLOCK_SIZE / SMALLEST_CELL)
    }

    #[inline(always)]
    pub fn get(&self, cell: AnyCell) -> Option<Reference> {
        let (block, index) = Self::place(cell);
        let (kind, number) = self.blocks.get(block.checked_sub(self.first_block?)?)?.as_ref()?[index];
        Some(Reference {
            kind,
            index: number.checked_sub(1)?,
        })
    }

    pub fn insert(&mut self, cell: AnyCell, reference: Reference) {
        let (block, index) = Self::place(cell);
        let first = *self.first_block.get_or_insert(block);
        if block < first {
            // NB: The heap is one region, so this happens a few times at the start of a walk.
            self.blocks.splice(0..0, (block..first).map(|_| None));
            self.first_block = Some(block);
        }
        let block = block - first.min(block);
        if block >= self.blocks.len() {
            self.blocks.resize_with(block + 1, || None);
        }
        let entries = self.blocks[block].get_or_insert_with(|| Box::new([(0, 0); CELLS_PER_BLOCK]));
        entries[index] = (reference.kind, reference.index + 1);
    }
}
