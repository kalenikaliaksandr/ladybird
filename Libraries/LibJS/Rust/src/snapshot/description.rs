/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! What is in a file, for people.

use super::kinds::all_kinds;
use super::stream::ByteReader;
use super::{MAGIC, Refusal};
use libsnapshot_rust::numbers::read_reference;
use libsnapshot_rust::wire::{Table, Wire, read_fields};

/// A table of the kinds in a file, with the number of cells and bytes of each, and the kinds of this build that it has none
/// of.
pub fn describe(file: &[u8]) -> Result<String, Refusal> {
    let mut input = ByteReader::new(super::checked_body(file)?);
    if input.raw(MAGIC.len()).ok() != Some(&MAGIC[..]) {
        return Err(Refusal::new("this is not a snapshot of this format"));
    }
    let mut output = String::new();
    let mut missing: std::collections::BTreeSet<&str> = all_kinds().iter().map(|kind| kind.name).collect();
    for _ in 0..input.count()? {
        let name = input.name()?;
        let meaning = input.unsigned()?;
        Wire::read(&mut input, 0)?;
        read_fields(&mut input, 0)?;
        let count = input.unsigned()?;
        for _ in 0..input.count()? {
            read_reference(&mut input)?;
        }
        let bytes = input.length_and_bytes()?.len() + input.length_and_bytes()?.len();
        if count != 0 {
            missing.remove(name);
        }
        output += &format!("{count:>9} {bytes:>11}  {name}");
        if meaning != 1 {
            output += &format!(", meaning {meaning}");
        }
        output.push('\n');
    }
    for _ in 0..input.count()? {
        if input.index()? != 0 {
            input.index()?;
        }
    }
    for _ in 0..input.count()? {
        let table = Table::read(&mut input)?;
        let bytes = table.entries.remaining();
        output += &format!("{:>9} {bytes:>11}  {}\n", table.count, table.name);
    }
    output += &format!("no cells of {} kinds: ", missing.len());
    output += &missing.into_iter().collect::<Vec<_>>().join(", ");
    output.push('\n');
    Ok(output)
}
