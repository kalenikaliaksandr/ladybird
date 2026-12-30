/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! What is in a file, for people.

use super::stream::ByteReader;
use super::{MAGIC, Refusal};
use libsnapshot_rust::wire::read_fields;

/// A table of the kinds in a file, with the number of cells and bytes of each.
pub fn describe(file: &[u8]) -> Result<String, Refusal> {
    let mut input = ByteReader::new(super::checked_body(file)?);
    if input.raw(MAGIC.len()).ok() != Some(&MAGIC[..]) {
        return Err(Refusal::new("this is not a snapshot of this format"));
    }
    let mut output = String::new();
    let names = input.unsigned()?;
    let name_bytes = input.length_and_bytes()?.len();
    output += &format!("{names:>9} {name_bytes:>11}  names\n");
    for _ in 0..input.count()? {
        let name = input.name()?;
        let version = input.unsigned()?;
        read_fields(&mut input, 0)?;
        let count = input.unsigned()?;
        let bytes = input.length_and_bytes()?.len() + input.length_and_bytes()?.len();
        output += &format!("{count:>9} {bytes:>11}  {name}");
        if version != 1 {
            output += &format!(" version {version}");
        }
        output.push('\n');
    }
    for _ in 0..input.count()? {
        if input.index()? != 0 {
            input.index()?;
        }
    }
    for table in [
        "sources",
        "functions",
        "lists of bindings",
        "template objects",
        "codes of paused functions",
        "lists of properties",
    ] {
        let count = input.unsigned()?;
        let bytes = input.length_and_bytes()?.len();
        output += &format!("{count:>9} {bytes:>11}  {table}\n");
    }
    let bytes = input.length_and_bytes()?.len();
    output += &format!("{:>9} {bytes:>11}  entries of weak collections\n", "");
    Ok(output)
}
