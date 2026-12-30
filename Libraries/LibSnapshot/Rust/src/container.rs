/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! One LBPAGE file. Hub owns the file key and commits the file only after write() succeeds.
//! Integers are little endian. Each chunk has a u32 length followed by that many bytes including the tag.

use std::io::{self, Read, Write};
use std::sync::mpsc::{SyncSender, sync_channel};
use std::thread;

use aes_gcm::{AeadInPlace, Aes256Gcm, KeyInit};
use flate2::{Compress, Decompress, FlushCompress, FlushDecompress, Status};
use sha2::{Digest, Sha256};

const MAGIC: &[u8; 6] = b"LBPAGE";
const VERSION: u16 = 1;
const ZSTD: u8 = 2;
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
    ZstdUnsupported,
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
    WorkerFailed,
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
    fn encode<S: Seal, C: Compression>(&self) -> Result<Vec<u8>, Error> {
        let mut bytes = MAGIC.to_vec();
        bytes.extend(VERSION.to_le_bytes());
        bytes.extend([C::ID, S::ID, build_length(&self.release)?, build_length(&self.commit)?]);
        bytes.extend(self.committed_at.to_le_bytes());
        bytes.extend(self.saved_at.to_le_bytes());
        bytes.extend(self.unpacked_size.to_le_bytes());
        bytes.extend(chunk_count(self.unpacked_size)?.to_le_bytes());
        bytes.extend(self.release.as_bytes());
        bytes.extend(self.commit.as_bytes());
        Ok(bytes)
    }

    fn decode<S: Seal, C: Compression>(input: &mut impl Read) -> Result<Self, Error> {
        if &read_array(input)? != MAGIC {
            return Err(Error::BadMagic);
        }
        if u16::from_le_bytes(read_array(input)?) != VERSION {
            return Err(Error::UnsupportedVersion);
        }
        let [compression, seal, release_length, commit_length] = read_array(input)?;
        if compression == ZSTD {
            return Err(Error::ZstdUnsupported);
        }
        if compression != C::ID {
            return Err(Error::UnsupportedCompression);
        }
        if seal != S::ID {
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

pub(super) trait Compression: Send {
    const ID: u8;

    fn compress(&self, bytes: &[u8]) -> Result<Vec<u8>, Error>;
    fn decompress(&self, bytes: &[u8], expected: usize) -> Result<Vec<u8>, Error>;
}

pub(super) struct Deflate;

impl Compression for Deflate {
    const ID: u8 = 1;

    fn compress(&self, bytes: &[u8]) -> Result<Vec<u8>, Error> {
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

    fn decompress(&self, bytes: &[u8], expected: usize) -> Result<Vec<u8>, Error> {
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
}

pub(super) trait Seal: Send {
    const ID: u8;
    const TAG_SIZE: usize;

    fn seal(&self, chunk: &Chunk, bytes: &mut Vec<u8>) -> Result<(), Error>;
    fn open(&self, chunk: &Chunk, bytes: &mut Vec<u8>) -> Result<(), Error>;
}

pub(super) struct Chunk {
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

impl Seal for Aes256Gcm {
    const ID: u8 = 1;
    const TAG_SIZE: usize = 16;

    fn seal(&self, chunk: &Chunk, bytes: &mut Vec<u8>) -> Result<(), Error> {
        self.encrypt_in_place(&chunk.nonce().into(), &chunk.associated_data(), bytes)
            .map_err(|_| Error::SealingFailed)
    }

    fn open(&self, chunk: &Chunk, bytes: &mut Vec<u8>) -> Result<(), Error> {
        self.decrypt_in_place(&chunk.nonce().into(), &chunk.associated_data(), bytes)
            .map_err(|_| Error::AuthenticationFailed)
    }
}

pub struct BodyWriter {
    sender: SyncSender<Vec<u8>>,
    pending: Vec<u8>,
    remaining: Option<u64>,
}

impl BodyWriter {
    pub fn push(&mut self, mut bytes: &[u8]) -> Result<(), Error> {
        self.remaining = self.remaining.and_then(|left| left.checked_sub(bytes.len() as u64));
        let remaining = self.remaining.ok_or(Error::WrongBodySize)?;
        while !bytes.is_empty() {
            if self.pending.is_empty() {
                self.pending
                    .reserve_exact(CHUNK_SIZE.min(remaining as usize + bytes.len()));
            }
            let count = bytes.len().min(CHUNK_SIZE - self.pending.len());
            self.pending.extend_from_slice(&bytes[..count]);
            bytes = &bytes[count..];
            if self.pending.len() == CHUNK_SIZE {
                self.sender
                    .send(std::mem::take(&mut self.pending))
                    .map_err(|_| Error::WorkerFailed)?;
            }
        }
        Ok(())
    }

    fn finish(self, size: u64) -> Result<(), Error> {
        if self.remaining != Some(0) {
            return Err(Error::WrongBodySize);
        }
        if size == 0 || !self.pending.is_empty() {
            self.sender.send(self.pending).map_err(|_| Error::WorkerFailed)?;
        }
        Ok(())
    }
}

/// A key for one attempt to write one file.
pub fn new_key() -> Result<[u8; 32], Error> {
    let mut key = [0; 32];
    getrandom::fill(&mut key).map_err(|_| Error::RandomnessUnavailable)?;
    Ok(key)
}

/// Supply the final size up front. Every chunk authenticates it. Use a fresh Hub key for every attempt.
pub fn write(
    output: &mut (impl Write + Send),
    key: &[u8; 32],
    header: &Header,
    produce: impl FnOnce(&mut BodyWriter) -> Result<(), Error>,
) -> Result<(), Error> {
    Codec::new(key).write_page(output, header, produce)
}

/// Consume verified chunks in order. Discard all state on error, including on a later chunk or at EOF.
pub fn read(
    input: &mut impl Read,
    key: &[u8; 32],
    consume: impl FnMut(&[u8]) -> Result<(), Error>,
) -> Result<Header, Error> {
    Codec::new(key).read_page(input, consume)
}

pub(super) struct Codec<S = Aes256Gcm, C = Deflate> {
    seal: S,
    compression: C,
}

impl Codec {
    pub(super) fn new(key: &[u8; 32]) -> Self {
        Self {
            seal: Aes256Gcm::new(key.into()),
            compression: Deflate,
        }
    }
}

impl<S: Seal, C: Compression> Codec<S, C> {
    fn write_page(
        self,
        output: &mut (impl Write + Send),
        header: &Header,
        produce: impl FnOnce(&mut BodyWriter) -> Result<(), Error>,
    ) -> Result<(), Error> {
        self.write_chunks(output, &header.encode::<S, C>()?, header.unpacked_size, produce)
    }

    fn read_page(
        self,
        input: &mut impl Read,
        consume: impl FnMut(&[u8]) -> Result<(), Error>,
    ) -> Result<Header, Error> {
        let header = Header::decode::<S, C>(input)?;
        self.read_chunks(input, &header.encode::<S, C>()?, header.unpacked_size, consume)?;
        Ok(header)
    }

    pub(super) fn write_chunks(
        self,
        output: &mut (impl Write + Send),
        header: &[u8],
        size: u64,
        produce: impl FnOnce(&mut BodyWriter) -> Result<(), Error>,
    ) -> Result<(), Error> {
        let count = chunk_count(size)?;
        let (sender, receiver) = sync_channel::<Vec<u8>>(1);
        thread::scope(|scope| {
            let worker = thread::Builder::new().spawn_scoped(scope, move || {
                output.write_all(header)?;
                let header_digest = Sha256::digest(header).into();
                for (index, bytes) in receiver.into_iter().enumerate() {
                    let number = index as u32;
                    let chunk = Chunk {
                        header_digest,
                        number,
                        last: number + 1 == count,
                    };
                    let mut packed = self.compression.compress(&bytes)?;
                    self.seal.seal(&chunk, &mut packed)?;
                    if packed.len() > MAX_SEALED_SIZE {
                        return Err(Error::InvalidChunkSize);
                    }
                    output.write_all(&(packed.len() as u32).to_le_bytes())?;
                    output.write_all(&packed)?;
                }
                output.flush()?;
                Ok(())
            })?;
            let mut writer = BodyWriter {
                sender,
                pending: Vec::new(),
                remaining: Some(size),
            };
            let result = produce(&mut writer).and_then(|()| writer.finish(size));
            worker.join().map_err(|_| Error::WorkerFailed)??;
            result
        })
    }

    pub(super) fn read_chunks(
        self,
        input: &mut impl Read,
        header: &[u8],
        size: u64,
        mut consume: impl FnMut(&[u8]) -> Result<(), Error>,
    ) -> Result<(), Error> {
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
            if length <= S::TAG_SIZE || length > MAX_SEALED_SIZE {
                return Err(Error::InvalidChunkSize);
            }
            let mut packed = vec![0; length];
            input.read_exact(&mut packed)?;
            self.seal.open(&chunk, &mut packed)?;
            let expected = remaining.min(CHUNK_SIZE);
            let bytes = self.compression.decompress(&packed, expected)?;
            if chunk.last && input.take(1).read_to_end(&mut Vec::new())? != 0 {
                return Err(Error::TrailingData);
            }
            consume(&bytes)?;
            remaining -= expected;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Seek, SeekFrom};
    use std::time::Instant;

    const KEY: [u8; 32] = [7; 32];

    struct Crc32 {
        file_number: u32,
    }

    impl Crc32 {
        fn checksum(&self, chunk: &Chunk, bytes: &[u8]) -> [u8; 4] {
            let mut crc = crc32fast::Hasher::new();
            crc.update(&self.file_number.to_le_bytes());
            crc.update(&chunk.associated_data());
            crc.update(bytes);
            crc.finalize().to_le_bytes()
        }
    }

    impl Seal for Crc32 {
        const ID: u8 = 0;
        const TAG_SIZE: usize = 4;

        fn seal(&self, chunk: &Chunk, bytes: &mut Vec<u8>) -> Result<(), Error> {
            bytes.extend(self.checksum(chunk, bytes));
            Ok(())
        }

        fn open(&self, chunk: &Chunk, bytes: &mut Vec<u8>) -> Result<(), Error> {
            let (body, crc) = bytes.split_last_chunk::<4>().ok_or(Error::Truncated)?;
            if self.checksum(chunk, body) != *crc {
                return Err(Error::AuthenticationFailed);
            }
            bytes.truncate(body.len());
            Ok(())
        }
    }

    fn unsealed() -> Codec<Crc32> {
        Codec {
            seal: Crc32 { file_number: 1 },
            compression: Deflate,
        }
    }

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

    fn encode<S: Seal>(codec: Codec<S>, header: &Header, body: &[u8]) -> Vec<u8> {
        let mut file = Vec::new();
        codec
            .write_page(&mut file, header, |writer| writer.push(body))
            .expect("write fixture");
        file
    }

    fn reject_before_output(mut file: &[u8], error: Error) {
        assert_eq!(read(&mut file, &KEY, |_| panic!("unchecked bytes")), Err(error));
    }

    fn mutations<S: Seal>(name: &str, codec: impl Fn() -> Codec<S>) {
        let data = sample(4096);
        let mut file = encode(codec(), &header(data.len()), &data);
        let mut bytes = Vec::new();
        assert_eq!(
            codec().read_page(&mut file.as_slice(), |chunk| {
                bytes.extend_from_slice(chunk);
                Ok(())
            }),
            Ok(header(data.len()))
        );
        assert_eq!(bytes, data);
        let rejected = |mut file: &[u8]| {
            codec()
                .read_page(&mut file, |_| panic!("released corrupt chunk"))
                .is_err()
        };
        for cut in 0..file.len() {
            assert!(rejected(&file[..cut]), "cut at {cut}");
        }
        for bit in 0..file.len() * 8 {
            file[bit / 8] ^= 1 << (bit % 8);
            assert!(rejected(&file), "flipped bit {bit}");
            file[bit / 8] ^= 1 << (bit % 8);
        }
        eprintln!("{name} refused {} cuts and {} bit flips", file.len(), file.len() * 8);
    }

    #[test]
    fn aes_every_bit_and_cut() {
        mutations("AES-GCM", || Codec::new(&KEY));
    }

    #[test]
    fn crc_every_bit_and_cut() {
        mutations("CRC-32", unsealed);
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
        Codec::new(&[42; 32])
            .seal
            .open(&chunk, &mut packed)
            .expect("open second chunk");
        assert_eq!(Deflate.decompress(&packed, 8).expect("deflate"), b"snapshot");
    }

    #[test]
    fn header_refusals() {
        let file = encode(Codec::new(&KEY), &header(1), b"x");
        for (offset, value, error) in [
            (0, 0, Error::BadMagic),
            (6, 2, Error::UnsupportedVersion),
            (8, ZSTD, Error::ZstdUnsupported),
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
        reject_before_output(&encode(unsealed(), &header(1), b"x"), Error::UnsupportedSeal);
    }

    #[test]
    fn authenticated_empty_body_and_wrong_key() {
        let mut file = encode(Codec::new(&[8; 32]), &header(0), b"");
        reject_before_output(&file, Error::AuthenticationFailed);
        file.truncate(header(0).encode::<Aes256Gcm, Deflate>().expect("header").len());
        reject_before_output(&file, Error::Truncated);
    }

    #[test]
    fn invalid_lengths() {
        let mut file = header(1).encode::<Aes256Gcm, Deflate>().expect("header");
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
        let mut file = header(size).encode::<Aes256Gcm, Deflate>().expect("header");
        let chunk = Chunk {
            header_digest: Sha256::digest(&file).into(),
            number: 0,
            last,
        };
        Codec::new(&KEY).seal.seal(&chunk, &mut packed).expect("seal fixture");
        file.extend((packed.len() as u32).to_le_bytes());
        file.extend(packed);
        file
    }

    #[test]
    fn last_flag_is_authenticated() {
        let packed = Deflate.compress(b"x").expect("compress");
        reject_before_output(&forged(1, packed, false), Error::AuthenticationFailed);
    }

    #[test]
    fn authenticated_malformed_deflate() {
        reject_before_output(&forged(1, vec![0xff], true), Error::InvalidDeflate);
        let mut packed = Deflate.compress(b"x").expect("compress");
        packed.extend([0, 1]);
        reject_before_output(&forged(1, packed, true), Error::TrailingCompressedData);
        let mut cut = Deflate.compress(b"x").expect("compress");
        cut.pop();
        reject_before_output(&forged(1, cut, true), Error::InvalidDeflate);
    }

    #[test]
    fn unpacked_size_is_exact_and_bounded() {
        let small = Deflate.compress(b"x").expect("compress");
        reject_before_output(&forged(2, small, true), Error::WrongBodySize);
        let large = Deflate.compress(&vec![0; CHUNK_SIZE]).expect("compress");
        reject_before_output(&forged(1, large, true), Error::InvalidDeflate);
    }

    fn parts<S: Seal>(codec: Codec<S>, saved_at: u64) -> [Vec<u8>; 3] {
        let mut data = vec![1; 2 * CHUNK_SIZE];
        data[CHUNK_SIZE..].fill(2);
        let mut header = header(data.len());
        header.saved_at = saved_at;
        let mut prefix = encode(codec, &header, &data);
        let mut first = prefix.split_off(header.encode::<S, Deflate>().expect("header").len());
        let length = u32::from_le_bytes(read_array(&mut first.as_slice()).expect("length"));
        let second = first.split_off(4 + length as usize);
        [prefix, first, second]
    }

    fn tampered_chunks<S: Seal>(codec: impl Fn() -> Codec<S>, foreign: Vec<u8>) {
        let [prefix, first, second] = parts(codec(), 1);
        let check = |chunks: &[&[u8]], expected: Error, accepted: usize| {
            let mut file = prefix.clone();
            for chunk in chunks {
                file.extend_from_slice(chunk);
            }
            let mut count = 0;
            let result = codec().read_page(&mut file.as_slice(), |bytes| {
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
        check(&[&first, &foreign], Error::AuthenticationFailed, 1);
        check(&[&first, &second, &first], Error::TrailingData, 1);
        check(&[&first, &second, &[0]], Error::TrailingData, 1);
    }

    #[test]
    fn cut_swapped_repeated_foreign_and_trailing_chunks() {
        let [_, _, foreign] = parts(Codec::new(&[9; 32]), 1);
        tampered_chunks(|| Codec::new(&KEY), foreign);
        let [_, _, foreign] = parts(unsealed(), 2);
        tampered_chunks(unsealed, foreign);
        let mut other = unsealed();
        other.seal.file_number = 2;
        let [_, _, foreign] = parts(other, 1);
        tampered_chunks(unsealed, foreign);
    }

    #[test]
    fn producer_size_and_error() {
        let mut sink = io::sink();
        let write_one = |out: &mut BodyWriter| out.push(b"x");
        assert_eq!(write(&mut sink, &KEY, &header(0), write_one), Err(Error::WrongBodySize));
        assert_eq!(write(&mut sink, &KEY, &header(2), write_one), Err(Error::WrongBodySize));
        assert_eq!(
            write(&mut sink, &KEY, &header(1), |_| Err(Error::SourceIsGone)),
            Err(Error::SourceIsGone)
        );
        let oversized = header(MAX_BODY_SIZE as usize + 1);
        assert_eq!(
            write(&mut sink, &KEY, &oversized, |_| panic!("oversized")),
            Err(Error::BodyTooLarge)
        );
        let mut invalid = header(0);
        invalid.release = "a".repeat(256);
        assert_eq!(
            write(&mut sink, &KEY, &invalid, |_| panic!("invalid")),
            Err(Error::InvalidBuild)
        );
    }

    #[test]
    fn producer_can_queue_the_next_chunk_during_compression() {
        use std::sync::mpsc::{Receiver, channel};
        use std::time::Duration;

        struct PausedCompressor {
            started: SyncSender<()>,
            resume: Receiver<()>,
        }

        impl Compression for PausedCompressor {
            const ID: u8 = Deflate::ID;

            fn compress(&self, _: &[u8]) -> Result<Vec<u8>, Error> {
                self.started.send(()).expect("announce first chunk");
                self.resume
                    .recv_timeout(Duration::from_secs(10))
                    .expect("second chunk queued");
                Err(Error::CompressionFailed)
            }

            fn decompress(&self, _: &[u8], _: usize) -> Result<Vec<u8>, Error> {
                panic!("unexpected read")
            }
        }

        let (started, wait) = sync_channel(1);
        let (queued, resume) = channel();
        let codec = Codec {
            seal: unsealed().seal,
            compression: PausedCompressor { started, resume },
        };
        let chunk = vec![0; CHUNK_SIZE];
        let result = codec.write_page(&mut io::sink(), &header(2 * CHUNK_SIZE), |writer| {
            writer.push(&chunk)?;
            wait.recv_timeout(Duration::from_secs(10)).expect("compressor running");
            writer.push(&chunk)?;
            queued.send(()).expect("resume compression");
            Ok(())
        });
        assert_eq!(result, Err(Error::CompressionFailed));
    }

    #[test]
    fn worker_io_error_reaches_producer() {
        struct BrokenSink(thread::ThreadId);

        impl Write for BrokenSink {
            fn write(&mut self, _: &[u8]) -> io::Result<usize> {
                assert_ne!(thread::current().id(), self.0);
                Err(io::ErrorKind::StorageFull.into())
            }

            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }

        let mut output = BrokenSink(thread::current().id());
        let data = vec![0; 4 * CHUNK_SIZE];
        let result = write(&mut output, &KEY, &header(data.len()), |writer| writer.push(&data));
        assert_eq!(result, Err(Error::Io(io::ErrorKind::StorageFull)));
    }

    #[test]
    fn deflate_with_nine_bit_literals() {
        let mut data = sample(CHUNK_SIZE);
        for byte in &mut data {
            *byte = 144 + *byte % 112;
        }
        let mut file = Vec::new();
        write(&mut file, &KEY, &header(data.len()), |writer| writer.push(&data)).expect("write high literals");
        let mut output = Vec::new();
        let result = read(&mut file.as_slice(), &KEY, |bytes| {
            output.extend_from_slice(bytes);
            Ok(())
        });
        assert_eq!(result, Ok(header(data.len())));
        assert_eq!(output, data);
    }

    fn measure<S: Seal>(size: usize, name: &str, codec: impl Fn() -> Codec<S>) {
        let mut file = tempfile::tempfile().expect("temporary output");
        let mut block = sample(CHUNK_SIZE.min(size));
        let start = Instant::now();
        codec()
            .write_page(&mut file, &header(size), |writer| {
                for offset in (0..size).step_by(CHUNK_SIZE) {
                    block[0] = (offset / CHUNK_SIZE) as u8;
                    for part in block[..(size - offset).min(CHUNK_SIZE)].chunks(7777) {
                        writer.push(part)?;
                    }
                }
                Ok(())
            })
            .expect("write");
        let write_time = start.elapsed();
        let packed = file.stream_position().expect("file length");
        file.seek(SeekFrom::Start(0)).expect("rewind");
        let start = Instant::now();
        let mut seen = 0;
        let result = codec().read_page(&mut file, |bytes| {
            if !block.is_empty() {
                block[0] = (seen / CHUNK_SIZE) as u8;
            }
            assert_eq!(bytes.len(), (size - seen).min(CHUNK_SIZE));
            assert_eq!(bytes, &block[..bytes.len()]);
            seen += bytes.len();
            Ok(())
        });
        let read_time = start.elapsed();
        assert_eq!(result, Ok(header(size)));
        assert_eq!(seen, size);
        let mb = size as f64 / 1e6;
        eprintln!(
            "{name} {size} bytes, file {packed} bytes, write {:.2} MB/s, read+compare {:.2} MB/s",
            mb / write_time.as_secs_f64(),
            mb / read_time.as_secs_f64()
        );
    }

    fn round_trip(size: usize) {
        let mut key = [0; 32];
        getrandom::fill(&mut key).expect("file key");
        measure(size, "AES-GCM", || Codec::new(&key));
        measure(size, "CRC-32", unsealed);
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
