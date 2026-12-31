/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! One LBPAGE file. Hub owns the file key and commits the file only after write() succeeds.
//! Integers are little endian. Each chunk has a u32 length followed by that many bytes including the tag.

use std::io::{self, Read, Write};
use std::time::{SystemTime, UNIX_EPOCH};

use aes_gcm::{AeadInPlace, Aes256Gcm, KeyInit};
use flate2::{Compress, Decompress, FlushCompress, FlushDecompress, Status};
use sha2::{Digest, Sha256};

const MAGIC: &[u8; 6] = b"LBPAGE";
const VERSION: u16 = 1;
const DEFLATE: u8 = 1;
const AES_GCM: u8 = 1;
const TAG_SIZE: usize = 16;
const CHUNK_SIZE: usize = 1024 * 1024;
// Fast deflate can use nine bits per literal. Allow for block headers and the seal as well.
const MAX_SEALED_SIZE: usize = CHUNK_SIZE + CHUNK_SIZE / 4;
pub const MAX_BODY_SIZE: u64 = 1024 * 1024 * 1024;

#[derive(Debug, PartialEq, Eq)]
pub enum Error {
    Io(io::ErrorKind),
    Truncated,
    BadMagic,
    UnsupportedVersion,
    UnsupportedCompression,
    UnsupportedSeal,
    InvalidBuild,
    BodyTooLarge,
    WrongChunkCount,
    WrongBodySize,
    InvalidChunkSize,
    CompressionFailed,
    InvalidDeflate,
    TrailingCompressedData,
    SealingFailed,
    AuthenticationFailed,
    TrailingData,
    RandomnessUnavailable,
    KeyDerivationFailed,
    SourceIsGone,
    SourceDigestMismatch,
    OutOfMemory,
}

impl From<io::Error> for Error {
    fn from(error: io::Error) -> Self {
        match error.kind() {
            io::ErrorKind::UnexpectedEof => Self::Truncated,
            kind => Self::Io(kind),
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub struct Header {
    pub release: String,
    pub commit: String,
    /// Seconds since the Unix epoch.
    pub committed_at: u64,
    pub saved_at: u64,
    pub unpacked_size: u64,
}

fn chunk_count(size: u64) -> Result<u32, Error> {
    if size > MAX_BODY_SIZE {
        return Err(Error::BodyTooLarge);
    }
    // Even the empty body has a last chunk authenticating the header.
    Ok(size.div_ceil(CHUNK_SIZE as u64).max(1) as u32)
}

fn read_array<const N: usize>(input: &mut impl Read) -> Result<[u8; N], Error> {
    let mut bytes = [0; N];
    input.read_exact(&mut bytes)?;
    Ok(bytes)
}

fn build_length(name: &str) -> Result<u8, Error> {
    if name.is_empty()
        || !name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b".+_-".contains(&byte))
    {
        return Err(Error::InvalidBuild);
    }
    u8::try_from(name.len()).map_err(|_| Error::InvalidBuild)
}

fn read_build(input: &mut impl Read, length: u8) -> Result<String, Error> {
    let mut bytes = vec![0; usize::from(length)];
    input.read_exact(&mut bytes)?;
    String::from_utf8(bytes).map_err(|_| Error::InvalidBuild)
}

impl Header {
    fn encode(&self) -> Result<Vec<u8>, Error> {
        let mut bytes = MAGIC.to_vec();
        bytes.extend(VERSION.to_le_bytes());
        bytes.extend([
            DEFLATE,
            AES_GCM,
            build_length(&self.release)?,
            build_length(&self.commit)?,
        ]);
        bytes.extend(self.committed_at.to_le_bytes());
        bytes.extend(self.saved_at.to_le_bytes());
        bytes.extend(self.unpacked_size.to_le_bytes());
        bytes.extend(chunk_count(self.unpacked_size)?.to_le_bytes());
        bytes.extend(self.release.as_bytes());
        bytes.extend(self.commit.as_bytes());
        Ok(bytes)
    }

    fn decode(input: &mut impl Read) -> Result<Self, Error> {
        if &read_array(input)? != MAGIC {
            return Err(Error::BadMagic);
        }
        if u16::from_le_bytes(read_array(input)?) != VERSION {
            return Err(Error::UnsupportedVersion);
        }
        let [compression, seal, release_length, commit_length] = read_array(input)?;
        if compression != DEFLATE {
            return Err(Error::UnsupportedCompression);
        }
        if seal != AES_GCM {
            return Err(Error::UnsupportedSeal);
        }
        let committed_at = u64::from_le_bytes(read_array(input)?);
        let saved_at = u64::from_le_bytes(read_array(input)?);
        let unpacked_size = u64::from_le_bytes(read_array(input)?);
        if u32::from_le_bytes(read_array(input)?) != chunk_count(unpacked_size)? {
            return Err(Error::WrongChunkCount);
        }
        Ok(Self {
            release: read_build(input, release_length)?,
            commit: read_build(input, commit_length)?,
            committed_at,
            saved_at,
            unpacked_size,
        })
    }
}

fn compress(bytes: &[u8]) -> Result<Vec<u8>, Error> {
    let mut output = Vec::with_capacity(MAX_SEALED_SIZE);
    let mut encoder = Compress::new(flate2::Compression::fast(), false);
    let status = encoder
        .compress_vec(bytes, &mut output, FlushCompress::Finish)
        .map_err(|_| Error::CompressionFailed)?;
    if status != Status::StreamEnd || encoder.total_in() != bytes.len() as u64 {
        return Err(Error::CompressionFailed);
    }
    Ok(output)
}

fn decompress(bytes: &[u8], expected: usize) -> Result<Vec<u8>, Error> {
    let mut output = vec![0; expected];
    let mut decoder = Decompress::new(false);
    let status = decoder
        .decompress(bytes, &mut output, FlushDecompress::Finish)
        .map_err(|_| Error::InvalidDeflate)?;
    if decoder.total_out() != expected as u64 {
        return Err(Error::WrongBodySize);
    }
    if status != Status::StreamEnd {
        return Err(Error::InvalidDeflate);
    }
    if decoder.total_in() != bytes.len() as u64 {
        return Err(Error::TrailingCompressedData);
    }
    Ok(output)
}

struct Chunk {
    header_digest: [u8; 32],
    number: u32,
    last: bool,
}

impl Chunk {
    fn nonce(&self) -> [u8; 12] {
        let mut nonce = [0; 12];
        nonce[..4].copy_from_slice(&self.number.to_le_bytes());
        nonce
    }

    fn associated_data(&self) -> [u8; 37] {
        let mut data = [0; 37];
        data[..32].copy_from_slice(&self.header_digest);
        data[32..36].copy_from_slice(&self.number.to_le_bytes());
        data[36] = u8::from(self.last);
        data
    }
}

fn seal(cipher: &Aes256Gcm, chunk: &Chunk, bytes: &mut Vec<u8>) -> Result<(), Error> {
    cipher
        .encrypt_in_place(&chunk.nonce().into(), &chunk.associated_data(), bytes)
        .map_err(|_| Error::SealingFailed)
}

fn open(cipher: &Aes256Gcm, chunk: &Chunk, bytes: &mut Vec<u8>) -> Result<(), Error> {
    cipher
        .decrypt_in_place(&chunk.nonce().into(), &chunk.associated_data(), bytes)
        .map_err(|_| Error::AuthenticationFailed)
}

/// The time as a header has it.
pub fn seconds_since_epoch() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |now| now.as_secs())
}

/// Every chunk authenticates the header. Use a fresh Hub key for every attempt.
pub fn write(output: &mut impl Write, key: &[u8; 32], header: &Header, body: &[u8]) -> Result<(), Error> {
    if header.unpacked_size != body.len() as u64 {
        return Err(Error::WrongBodySize);
    }
    write_chunks(output, key, &header.encode()?, body)
}

/// Consume verified chunks in order. Discard all state on error, including on a later chunk or at EOF.
pub fn read(
    input: &mut impl Read,
    key: &[u8; 32],
    consume: impl FnMut(&[u8]) -> Result<(), Error>,
) -> Result<Header, Error> {
    let header = Header::decode(input)?;
    read_chunks(input, key, &header.encode()?, header.unpacked_size, consume)?;
    Ok(header)
}

/// The same, with the whole body at once.
pub fn read_whole(input: &mut impl Read, key: &[u8; 32]) -> Result<(Header, Vec<u8>), Error> {
    let mut body = Vec::new();
    let header = read(input, key, |chunk| {
        body.extend_from_slice(chunk);
        Ok(())
    })?;
    Ok((header, body))
}

pub(super) fn write_chunks(output: &mut impl Write, key: &[u8; 32], header: &[u8], body: &[u8]) -> Result<(), Error> {
    let cipher = Aes256Gcm::new(key.into());
    let count = chunk_count(body.len() as u64)?;
    let header_digest = Sha256::digest(header).into();
    output.write_all(header)?;
    let mut rest = body;
    for number in 0..count {
        let (bytes, after) = rest.split_at(rest.len().min(CHUNK_SIZE));
        rest = after;
        let chunk = Chunk {
            header_digest,
            number,
            last: number + 1 == count,
        };
        let mut packed = compress(bytes)?;
        seal(&cipher, &chunk, &mut packed)?;
        if packed.len() > MAX_SEALED_SIZE {
            return Err(Error::InvalidChunkSize);
        }
        output.write_all(&(packed.len() as u32).to_le_bytes())?;
        output.write_all(&packed)?;
    }
    output.flush()?;
    Ok(())
}

pub(super) fn read_chunks(
    input: &mut impl Read,
    key: &[u8; 32],
    header: &[u8],
    size: u64,
    mut consume: impl FnMut(&[u8]) -> Result<(), Error>,
) -> Result<(), Error> {
    let cipher = Aes256Gcm::new(key.into());
    let count = chunk_count(size)?;
    let header_digest = Sha256::digest(header).into();
    let mut remaining = size as usize;
    for number in 0..count {
        let chunk = Chunk {
            header_digest,
            number,
            last: number + 1 == count,
        };
        let length = u32::from_le_bytes(read_array(input)?) as usize;
        if length <= TAG_SIZE || length > MAX_SEALED_SIZE {
            return Err(Error::InvalidChunkSize);
        }
        let mut packed = vec![0; length];
        input.read_exact(&mut packed)?;
        open(&cipher, &chunk, &mut packed)?;
        let expected = remaining.min(CHUNK_SIZE);
        let bytes = decompress(&packed, expected)?;
        if chunk.last && input.take(1).read_to_end(&mut Vec::new())? != 0 {
            return Err(Error::TrailingData);
        }
        consume(&bytes)?;
        remaining -= expected;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Seek, SeekFrom};
    use std::time::Instant;

    const KEY: [u8; 32] = [7; 32];

    fn header(size: usize) -> Header {
        Header {
            release: "2026.52.1".into(),
            commit: "7336179b504".into(),
            committed_at: 1700000000,
            saved_at: 1800000000,
            unpacked_size: size as u64,
        }
    }

    fn sample(size: usize) -> Vec<u8> {
        let mut state = 0x12345678_u32;
        (0..size)
            .map(|_| {
                state ^= state << 13;
                state ^= state >> 17;
                state ^= state << 5;
                state as u8
            })
            .collect()
    }

    fn encode(key: &[u8; 32], header: &Header, body: &[u8]) -> Vec<u8> {
        let mut file = Vec::new();
        write(&mut file, key, header, body).expect("write fixture");
        file
    }

    fn reject_before_output(mut file: &[u8], error: Error) {
        assert_eq!(read(&mut file, &KEY, |_| panic!("unchecked bytes")), Err(error));
    }

    #[test]
    fn every_bit_and_cut() {
        let data = sample(4096);
        let mut file = encode(&KEY, &header(data.len()), &data);
        let mut bytes = Vec::new();
        assert_eq!(
            read(&mut file.as_slice(), &KEY, |chunk| {
                bytes.extend_from_slice(chunk);
                Ok(())
            }),
            Ok(header(data.len()))
        );
        assert_eq!(bytes, data);
        let rejected = |mut file: &[u8]| read(&mut file, &KEY, |_| panic!("released corrupt chunk")).is_err();
        for cut in 0..file.len() {
            assert!(rejected(&file[..cut]), "cut at {cut}");
        }
        for bit in 0..file.len() * 8 {
            file[bit / 8] ^= 1 << (bit % 8);
            assert!(rejected(&file), "flipped bit {bit}");
            file[bit / 8] ^= 1 << (bit % 8);
        }
    }

    #[test]
    fn version_one_fixture() {
        // Independently encoded with zlib and OpenSSL.
        let file = hex::decode(concat!(
            "4c42504147450100010103070a000000000000001400000000000000080000000000000001000000312e3061626364656630",
            "1a000000f36f699681d1879079fe07d3593433a782d8d1e54fb9eec1e773"
        ))
        .expect("fixture");
        let mut body = Vec::new();
        let header = read(&mut file.as_slice(), &[42; 32], |bytes| {
            body.extend_from_slice(bytes);
            Ok(())
        })
        .expect("read v1");
        assert_eq!(header.release, "1.0");
        assert_eq!(header.commit, "abcdef0");
        assert_eq!(
            (header.committed_at, header.saved_at, header.unpacked_size),
            (10, 20, 8)
        );
        assert_eq!(body, b"snapshot");

        let chunk = Chunk {
            header_digest: Sha256::digest(&file[..50]).into(),
            number: 1,
            last: true,
        };
        let mut packed = hex::decode("4ddb8d49803c389cd8b35a41720232844c386026c631c9a9c482").expect("second nonce");
        open(&Aes256Gcm::new(&[42; 32].into()), &chunk, &mut packed).expect("open second chunk");
        assert_eq!(decompress(&packed, 8).expect("deflate"), b"snapshot");
    }

    #[test]
    fn header_refusals() {
        let file = encode(&KEY, &header(1), b"x");
        for (offset, value, error) in [
            (0, 0, Error::BadMagic),
            (6, 2, Error::UnsupportedVersion),
            (8, 255, Error::UnsupportedCompression),
            (9, 0, Error::UnsupportedSeal),
            (10, 0, Error::InvalidBuild),
            (40, 0xff, Error::InvalidBuild),
            (40, b'3', Error::AuthenticationFailed),
            (36, 0, Error::WrongChunkCount),
            (36, 2, Error::WrongChunkCount),
        ] {
            let mut changed = file.clone();
            changed[offset] = value;
            reject_before_output(&changed, error);
        }
        let mut oversized = file;
        oversized[28..36].copy_from_slice(&(MAX_BODY_SIZE + 1).to_le_bytes());
        reject_before_output(&oversized, Error::BodyTooLarge);
        assert_eq!(chunk_count(MAX_BODY_SIZE), Ok(1024));
    }

    #[test]
    fn authenticated_empty_body_and_wrong_key() {
        let mut file = encode(&[8; 32], &header(0), b"");
        reject_before_output(&file, Error::AuthenticationFailed);
        file.truncate(header(0).encode().expect("header").len());
        reject_before_output(&file, Error::Truncated);
    }

    #[test]
    fn invalid_lengths() {
        let mut file = header(1).encode().expect("header");
        let offset = file.len();
        for size in [0, 16, MAX_SEALED_SIZE as u32 + 1, u32::MAX] {
            file.truncate(offset);
            file.extend(size.to_le_bytes());
            reject_before_output(&file, Error::InvalidChunkSize);
        }
        file.truncate(offset);
        file.extend((MAX_SEALED_SIZE as u32).to_le_bytes());
        reject_before_output(&file, Error::Truncated);
    }

    fn forged(size: usize, mut packed: Vec<u8>, last: bool) -> Vec<u8> {
        let mut file = header(size).encode().expect("header");
        let chunk = Chunk {
            header_digest: Sha256::digest(&file).into(),
            number: 0,
            last,
        };
        seal(&Aes256Gcm::new(&KEY.into()), &chunk, &mut packed).expect("seal fixture");
        file.extend((packed.len() as u32).to_le_bytes());
        file.extend(packed);
        file
    }

    #[test]
    fn last_flag_is_authenticated() {
        let packed = compress(b"x").expect("compress");
        reject_before_output(&forged(1, packed, false), Error::AuthenticationFailed);
    }

    #[test]
    fn authenticated_malformed_deflate() {
        reject_before_output(&forged(1, vec![0xff], true), Error::InvalidDeflate);
        let mut packed = compress(b"x").expect("compress");
        packed.extend([0, 1]);
        reject_before_output(&forged(1, packed, true), Error::TrailingCompressedData);
        let mut cut = compress(b"x").expect("compress");
        cut.pop();
        reject_before_output(&forged(1, cut, true), Error::InvalidDeflate);
    }

    #[test]
    fn unpacked_size_is_exact_and_bounded() {
        let small = compress(b"x").expect("compress");
        reject_before_output(&forged(2, small, true), Error::WrongBodySize);
        let large = compress(&vec![0; CHUNK_SIZE]).expect("compress");
        reject_before_output(&forged(1, large, true), Error::InvalidDeflate);
    }

    fn parts(key: &[u8; 32], saved_at: u64) -> [Vec<u8>; 3] {
        let mut data = vec![1; 2 * CHUNK_SIZE];
        data[CHUNK_SIZE..].fill(2);
        let mut header = header(data.len());
        header.saved_at = saved_at;
        let mut prefix = encode(key, &header, &data);
        let mut first = prefix.split_off(header.encode().expect("header").len());
        let length = u32::from_le_bytes(read_array(&mut first.as_slice()).expect("length"));
        let second = first.split_off(4 + length as usize);
        [prefix, first, second]
    }

    #[test]
    fn cut_swapped_repeated_foreign_and_trailing_chunks() {
        let [prefix, first, second] = parts(&KEY, 1);
        let check = |chunks: &[&[u8]], expected: Error, accepted: usize| {
            let mut file = prefix.clone();
            for chunk in chunks {
                file.extend_from_slice(chunk);
            }
            let mut count = 0;
            let result = read(&mut file.as_slice(), &KEY, |bytes| {
                assert_eq!(bytes.len(), CHUNK_SIZE);
                assert!(bytes.iter().all(|&b| b == 1));
                count += 1;
                Ok(())
            });
            assert_eq!(result, Err(expected));
            assert_eq!(count, accepted);
        };
        check(&[&first], Error::Truncated, 1);
        check(&[&second, &first], Error::AuthenticationFailed, 0);
        check(&[&first, &first], Error::AuthenticationFailed, 1);
        let [_, _, of_another_key] = parts(&[9; 32], 1);
        check(&[&first, &of_another_key], Error::AuthenticationFailed, 1);
        let [_, _, of_another_header] = parts(&KEY, 2);
        check(&[&first, &of_another_header], Error::AuthenticationFailed, 1);
        check(&[&first, &second, &first], Error::TrailingData, 1);
        check(&[&first, &second, &[0]], Error::TrailingData, 1);
    }

    #[test]
    fn header_must_fit_the_body() {
        let write = |header: &Header, body: &[u8]| write(&mut io::sink(), &KEY, header, body);
        assert_eq!(write(&header(0), b"x"), Err(Error::WrongBodySize));
        assert_eq!(write(&header(2), b"x"), Err(Error::WrongBodySize));
        let mut invalid = header(0);
        invalid.release = "a".repeat(256);
        assert_eq!(write(&invalid, b""), Err(Error::InvalidBuild));
    }

    #[test]
    fn full_disk() {
        let mut output = [0; CHUNK_SIZE / 2];
        let data = sample(CHUNK_SIZE);
        assert_eq!(
            write(&mut output.as_mut_slice(), &KEY, &header(data.len()), &data),
            Err(Error::Io(io::ErrorKind::WriteZero))
        );
    }

    #[test]
    fn deflate_with_nine_bit_literals() {
        let mut data = sample(CHUNK_SIZE);
        for byte in &mut data {
            *byte = 144 + *byte % 112;
        }
        let mut file = Vec::new();
        write(&mut file, &KEY, &header(data.len()), &data).expect("write high literals");
        let mut output = Vec::new();
        let result = read(&mut file.as_slice(), &KEY, |bytes| {
            output.extend_from_slice(bytes);
            Ok(())
        });
        assert_eq!(result, Ok(header(data.len())));
        assert_eq!(output, data);
    }

    fn round_trip(size: usize) {
        let mut key = [0; 32];
        getrandom::fill(&mut key).expect("file key");
        let mut body = sample(CHUNK_SIZE.min(size)).repeat(size.div_ceil(CHUNK_SIZE));
        body.truncate(size);
        for (number, chunk) in body.chunks_mut(CHUNK_SIZE).enumerate() {
            chunk[0] = number as u8;
        }
        let mut file = tempfile::tempfile().expect("temporary output");
        let start = Instant::now();
        write(&mut file, &key, &header(size), &body).expect("write");
        let write_time = start.elapsed();
        let packed = file.stream_position().expect("file length");
        file.seek(SeekFrom::Start(0)).expect("rewind");
        let start = Instant::now();
        let mut rest = body.as_slice();
        let result = read(&mut file, &key, |bytes| {
            rest = rest.strip_prefix(bytes).expect("the same bytes");
            Ok(())
        });
        let read_time = start.elapsed();
        assert_eq!(result, Ok(header(size)));
        assert_eq!(rest, b"");
        let mb = size as f64 / 1e6;
        eprintln!(
            "{size} bytes, file {packed} bytes, write {:.2} MB/s, read+compare {:.2} MB/s",
            mb / write_time.as_secs_f64(),
            mb / read_time.as_secs_f64()
        );
    }

    #[test]
    fn round_trip_empty() {
        round_trip(0);
    }

    #[test]
    fn round_trip_one_byte() {
        round_trip(1);
    }

    #[test]
    fn round_trip_under_one_chunk() {
        round_trip(CHUNK_SIZE - 1);
    }

    #[test]
    fn round_trip_one_chunk() {
        round_trip(CHUNK_SIZE);
    }

    #[test]
    fn round_trip_over_one_chunk() {
        round_trip(CHUNK_SIZE + 1);
    }

    #[test]
    fn round_trip_300_mib() {
        round_trip(300 * CHUNK_SIZE);
    }
}
