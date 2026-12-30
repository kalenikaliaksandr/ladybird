/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! The bytes of a snapshot: numbers with seven bits per byte, everything else in little-endian byte order. Everything has
//! one form only, so writing what was read gives the same bytes again.

use ak::{Utf16String, Utf16StringUnits};

use crate::kind::Refusal;

#[derive(Default)]
pub struct ByteWriter {
    pub bytes: Vec<u8>,
}

impl ByteWriter {
    #[inline]
    pub fn byte(&mut self, value: u8) {
        self.bytes.push(value);
    }

    /// Seven bits per byte, the lowest first, with the highest bit of a byte saying that more follow.
    #[inline]
    pub fn unsigned(&mut self, mut value: u64) {
        while value >= 0x80 {
            self.bytes.push(value as u8 | 0x80);
            value >>= 7;
        }
        self.bytes.push(value as u8);
    }

    #[inline]
    pub fn signed(&mut self, value: i64) {
        self.unsigned(((value << 1) ^ (value >> 63)) as u64);
    }

    #[inline]
    pub fn double(&mut self, value: f64) {
        self.bytes.extend_from_slice(&value.to_bits().to_le_bytes());
    }

    #[inline]
    pub fn raw(&mut self, bytes: &[u8]) {
        self.bytes.extend_from_slice(bytes);
    }

    pub fn length_and_bytes(&mut self, bytes: &[u8]) {
        self.unsigned(bytes.len() as u64);
        self.bytes.extend_from_slice(bytes);
    }

    pub fn text(&mut self, text: Utf16StringUnits<'_>) {
        match text {
            Utf16StringUnits::Ascii(units) | Utf16StringUnits::Latin1(units) => {
                self.unsigned((units.len() as u64) << 1);
                self.bytes.extend_from_slice(units);
            }
            Utf16StringUnits::Utf16(units) => {
                self.unsigned((units.len() as u64) << 1 | 1);
                self.bytes.extend(units.iter().copied().flat_map(u16::to_le_bytes));
            }
        }
    }

    pub fn name(&mut self, name: &str) {
        self.length_and_bytes(name.as_bytes());
    }
}

/// Text of a snapshot, still in its bytes.
#[derive(Clone, Copy)]
pub enum Text<'a> {
    Latin1(&'a [u8]),
    /// Little-endian code units.
    Utf16(&'a [u8]),
}

impl Text<'_> {
    pub fn to_utf16_string(self) -> Utf16String {
        match self {
            Text::Latin1(bytes) => Utf16String::from_latin1(bytes),
            Text::Utf16(bytes) => {
                let units: Vec<u16> = bytes
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .map(|unit| u16::from_le_bytes(*unit))
                    .collect();
                Utf16String::from_utf16(&units)
            }
        }
    }
}

/// What is left to read of a part of a file. Every length in it is a claim that is checked against what is there.
#[derive(Clone, Copy)]
pub struct ByteReader<'a> {
    rest: &'a [u8],
}

impl<'a> ByteReader<'a> {
    pub fn new(bytes: &'a [u8]) -> Self {
        Self { rest: bytes }
    }

    pub fn remaining(&self) -> usize {
        self.rest.len()
    }

    pub fn is_at_end(&self) -> bool {
        self.rest.is_empty()
    }

    #[inline]
    pub fn raw(&mut self, length: usize) -> Result<&'a [u8], Refusal> {
        let (taken, rest) = self.rest.split_at_checked(length).ok_or_else(Refusal::truncated)?;
        self.rest = rest;
        Ok(taken)
    }

    #[inline]
    pub fn byte(&mut self) -> Result<u8, Refusal> {
        let (&byte, rest) = self.rest.split_first().ok_or_else(Refusal::truncated)?;
        self.rest = rest;
        Ok(byte)
    }

    #[inline]
    pub fn unsigned(&mut self) -> Result<u64, Refusal> {
        let first = self.byte()?;
        if first < 0x80 {
            return Ok(u64::from(first));
        }
        self.long_unsigned(first)
    }

    #[inline]
    fn long_unsigned(&mut self, first: u8) -> Result<u64, Refusal> {
        let mut value = u64::from(first & 0x7f);
        for shift in (7..70).step_by(7) {
            let byte = self.byte()?;
            if byte == 0 || (shift == 63 && byte > 1) {
                return Err(Refusal::damaged("a number is not in its shortest form"));
            }
            value |= u64::from(byte & 0x7f) << shift;
            if byte < 0x80 {
                return Ok(value);
            }
        }
        Err(Refusal::damaged("a number is too long"))
    }

    #[inline]
    pub fn index(&mut self) -> Result<u32, Refusal> {
        let first = self.byte()?;
        if first < 0x80 {
            return Ok(u32::from(first));
        }
        // References on large pages commonly use three bytes.
        if let [second, third, rest @ ..] = self.rest
            && *second >= 0x80
            && (1..0x80).contains(third)
        {
            self.rest = rest;
            return Ok(u32::from(first & 0x7f) | (u32::from(second & 0x7f) << 7) | (u32::from(*third) << 14));
        }
        u32::try_from(self.long_unsigned(first)?).map_err(|_| Refusal::damaged("an index is too large"))
    }

    /// A count of things that take at least a byte each, so that a file cannot ask for more memory than it has bytes for.
    #[inline]
    pub fn count(&mut self) -> Result<usize, Refusal> {
        let count = self.unsigned()?;
        if count > self.rest.len() as u64 {
            return Err(Refusal::damaged("a count is larger than the file"));
        }
        Ok(count as usize)
    }

    #[inline]
    pub fn signed(&mut self) -> Result<i64, Refusal> {
        let value = self.unsigned()?;
        Ok((value >> 1) as i64 ^ -((value & 1) as i64))
    }

    #[inline]
    pub fn double(&mut self) -> Result<f64, Refusal> {
        let bytes = self.raw(8)?.try_into().expect("eight bytes were taken");
        Ok(f64::from_bits(u64::from_le_bytes(bytes)))
    }

    pub fn length_and_bytes(&mut self) -> Result<&'a [u8], Refusal> {
        let length = self.count()?;
        self.raw(length)
    }

    pub fn text(&mut self) -> Result<Utf16String, Refusal> {
        Ok(self.text_units()?.to_utf16_string())
    }

    #[inline]
    pub fn text_units(&mut self) -> Result<Text<'a>, Refusal> {
        let header = self.unsigned()?;
        let length = usize::try_from(header >> 1).map_err(|_| Refusal::truncated())?;
        if length > ak::MAX_LENGTH_IN_CODE_UNITS {
            return Err(Refusal::damaged("a string is longer than strings can be"));
        }
        if header & 1 == 0 {
            return Ok(Text::Latin1(self.raw(length)?));
        }
        let bytes = self.raw(length.checked_mul(2).ok_or_else(Refusal::truncated)?)?;
        Ok(Text::Utf16(bytes))
    }

    pub fn name(&mut self) -> Result<&'a str, Refusal> {
        core::str::from_utf8(self.length_and_bytes()?).map_err(|_| Refusal::damaged("a name is not UTF-8"))
    }
}
