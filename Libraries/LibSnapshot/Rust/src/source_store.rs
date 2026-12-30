/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! Immutable sources in Hub's private cache directory. A source header is LBSRC, version 1,
//! a fresh 32-byte salt and a little-endian u64 size, followed by deflate/AES-GCM chunks.

use std::collections::HashSet;
use std::fs::{self, File};
use std::io::{ErrorKind, Read};
use std::path::{Path, PathBuf};

use hkdf::Hkdf;
use sha2::{Digest, Sha256};

use super::container::{Codec, Error, MAX_BODY_SIZE};

const MAGIC: &[u8; 6] = b"LBSRC\x01";
const TEMP_PREFIX: &str = ".lbsource-";
const TEMP_RANDOM_LENGTH: usize = 16;
const TEMP_SUFFIX: &str = ".tmp";
const SUFFIX: &str = ".source";

pub type SourceDigest = [u8; 32];

fn is_temporary_name(name: &str) -> bool {
    name.strip_prefix(TEMP_PREFIX)
        .and_then(|tail| tail.strip_suffix(TEMP_SUFFIX))
        .is_some_and(|id| id.len() == TEMP_RANDOM_LENGTH && id.bytes().all(|byte| byte.is_ascii_alphanumeric()))
}

pub struct SourceStore<'a> {
    directory: &'a Path,
    profile_key: &'a [u8; 32],
}

impl<'a> SourceStore<'a> {
    pub fn new(directory: &'a Path, profile_key: &'a [u8; 32]) -> Self {
        Self { directory, profile_key }
    }

    fn path(&self, digest: &SourceDigest) -> PathBuf {
        self.directory.join(format!("{}{SUFFIX}", hex::encode(digest)))
    }

    fn codec(&self, salt: &[u8], digest: &SourceDigest) -> Result<Codec, Error> {
        let mut key = [0; 32];
        Hkdf::<Sha256>::new(Some(salt), self.profile_key)
            .expand_multi_info(&[b"LBPAGE source v1", digest], &mut key)
            .map_err(|_| Error::KeyDerivationFailed)?;
        Ok(Codec::new(&key))
    }

    pub fn put(&self, text: &[u8]) -> Result<SourceDigest, Error> {
        let size = text.len() as u64;
        if size > MAX_BODY_SIZE {
            return Err(Error::BodyTooLarge);
        }
        let digest = Sha256::digest(text).into();
        match self.read(&digest, |_| Ok(())) {
            Ok(()) => return Ok(digest),
            Err(Error::SourceIsGone) => {}
            Err(error) => return Err(error),
        }

        // Two writers of the same digest must never reuse a GCM key and chunk number.
        let mut salt = [0; 32];
        getrandom::fill(&mut salt).map_err(|_| Error::RandomnessUnavailable)?;
        let mut header = MAGIC.to_vec();
        header.extend(salt);
        header.extend(size.to_le_bytes());
        let mut temporary = tempfile::Builder::new()
            .prefix(TEMP_PREFIX)
            .rand_bytes(TEMP_RANDOM_LENGTH)
            .suffix(TEMP_SUFFIX)
            .tempfile_in(self.directory)?;
        self.codec(&salt, &digest)?
            .write_chunks(temporary.as_file_mut(), &header, size, |writer| writer.push(text))?;
        temporary.as_file().sync_all()?;

        // Close before replacing on Windows. An open destination can also prevent replacement.
        if let Err(failure) = temporary.into_temp_path().persist(self.path(&digest)) {
            match self.read(&digest, |_| Ok(())) {
                Ok(()) => {}
                Err(Error::SourceIsGone) => return Err(failure.error.into()),
                Err(error) => return Err(error),
            }
        }
        Ok(digest)
    }

    pub fn get(&self, digest: &SourceDigest) -> Result<Vec<u8>, Error> {
        let mut text = Vec::new();
        self.read(digest, |chunk| {
            text.try_reserve(chunk.len()).map_err(|_| Error::OutOfMemory)?;
            text.extend_from_slice(chunk);
            Ok(())
        })?;
        Ok(text)
    }

    fn read(&self, digest: &SourceDigest, mut consume: impl FnMut(&[u8]) -> Result<(), Error>) -> Result<(), Error> {
        let mut input = File::open(self.path(digest)).map_err(|error| match error.kind() {
            ErrorKind::NotFound => Error::SourceIsGone,
            _ => error.into(),
        })?;
        let mut header = [0; MAGIC.len() + 32 + 8];
        input.read_exact(&mut header)?;
        let (prefix, size) = header.split_last_chunk::<8>().ok_or(Error::Truncated)?;
        let salt = prefix.strip_prefix(MAGIC).ok_or(Error::BadMagic)?;
        let mut hash = Sha256::new();
        self.codec(salt, digest)?
            .read_chunks(&mut input, &header, u64::from_le_bytes(*size), |bytes| {
                hash.update(bytes);
                consume(bytes)
            })?;
        if hash.finalize().as_slice() != digest {
            return Err(Error::SourceDigestMismatch);
        }
        Ok(())
    }

    /// Run with the complete set of digests from Hub's records, while no saves are in progress.
    pub fn forget_all_but(&self, keep: &HashSet<SourceDigest>) -> Result<(), Error> {
        for entry in fs::read_dir(self.directory)? {
            let entry = entry?;
            let name = entry.file_name();
            let Some(name) = name.to_str() else { continue };
            if let Some(hex) = name.strip_suffix(SUFFIX) {
                let mut digest = [0; 32];
                if hex.bytes().any(|byte| byte.is_ascii_uppercase())
                    || hex::decode_to_slice(hex, &mut digest).is_err()
                    || keep.contains(&digest)
                {
                    continue;
                }
            } else if !is_temporary_name(name) {
                continue;
            }
            if entry.file_type()?.is_file()
                && let Err(error) = fs::remove_file(entry.path())
                && error.kind() != ErrorKind::NotFound
            {
                return Err(error.into());
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::env;
    use std::process::{Child, Command};
    use std::thread;
    use std::time::{Duration, Instant};

    const KEY: [u8; 32] = [3; 32];

    #[test]
    fn version_one_source_fixture() {
        let directory = tempfile::tempdir().expect("cache");
        let store = SourceStore::new(directory.path(), &KEY);
        let digest = Sha256::digest(b"snapshot").into();
        let file = hex::decode(concat!(
            "4c425352430163636363636363636363636363636363636363636363636363636363636363630800000000000000",
            "1a000000c5174f9da93c6862043b25ffc9c8f1b10451ad3e808fef7d836e"
        ))
        .expect("fixture");
        fs::write(store.path(&digest), file).expect("save fixture");
        assert_eq!(store.get(&digest).expect("read v1"), b"snapshot");
    }

    #[test]
    fn one_file_per_digest_and_new_salt_on_recreation() {
        let directory = tempfile::tempdir().expect("cache");
        let store = SourceStore::new(directory.path(), &KEY);
        let text = b"abc";
        let digest = store.put(text).expect("put");
        assert_eq!(
            hex::encode(digest),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        let path = store.path(&digest);
        let original = fs::read(&path).expect("sealed bytes");
        assert_eq!(store.put(text), Ok(digest));
        assert_eq!(fs::read(&path).expect("same file"), original);
        assert_eq!(store.get(&digest).expect("get"), text);
        store.forget_all_but(&HashSet::new()).expect("sweep");
        assert_eq!(store.get(&digest), Err(Error::SourceIsGone));
        assert_eq!(store.put(text), Ok(digest));
        let recreated = fs::read(path).expect("new file");
        assert_ne!(original[6..38], recreated[6..38]);
        assert_eq!(store.get(&digest).expect("get"), text);
    }

    #[test]
    fn sweep_preserves_live_sources_and_other_files() {
        let directory = tempfile::tempdir().expect("cache");
        let store = SourceStore::new(directory.path(), &KEY);
        let keep = store.put(b"").expect("empty source");
        let remove = store.put(b"unused").expect("put");
        let other_names = [
            "foo.source",
            "bar.tmp",
            "abc.record",
            "abc.image",
            ".lbsource-unrelated.tmp",
        ];
        for name in other_names {
            fs::write(directory.path().join(name), []).expect("unrelated file");
        }
        store.forget_all_but(&HashSet::from([keep])).expect("sweep");
        assert_eq!(store.get(&remove), Err(Error::SourceIsGone));
        assert_eq!(store.get(&keep), Ok(Vec::new()));
        for name in other_names {
            assert!(directory.path().join(name).exists(), "{name}");
        }
    }

    #[test]
    fn missing_corrupt_and_wrong_profile() {
        let directory = tempfile::tempdir().expect("cache");
        let store = SourceStore::new(directory.path(), &KEY);
        assert_eq!(store.get(&[0; 32]), Err(Error::SourceIsGone));
        let digest = store.put(b"one").expect("put");
        let other = SourceStore::new(directory.path(), &[4; 32]);
        assert_eq!(other.get(&digest), Err(Error::AuthenticationFailed));
        let path = store.path(&digest);
        let mut bytes = fs::read(&path).expect("sealed source");
        bytes[6] ^= 1;
        fs::write(&path, &bytes).expect("change salt");
        assert_eq!(store.get(&digest), Err(Error::AuthenticationFailed));
        assert_eq!(store.put(b"one"), Err(Error::AuthenticationFailed));
        fs::write(&path, &bytes[..10]).expect("truncate");
        assert_eq!(store.get(&digest), Err(Error::Truncated));
        let second = store.put(b"two").expect("put second");
        fs::copy(store.path(&second), &path).expect("substitute source");
        assert_eq!(store.get(&digest), Err(Error::AuthenticationFailed));
    }

    #[test]
    fn even_a_valid_seal_must_match_the_requested_digest() {
        let directory = tempfile::tempdir().expect("cache");
        let store = SourceStore::new(directory.path(), &KEY);
        let digest = [1; 32];
        let salt = [2; 32];
        let mut header = MAGIC.to_vec();
        header.extend(salt);
        header.extend(1_u64.to_le_bytes());
        let mut file = File::create(store.path(&digest)).expect("fixture");
        store
            .codec(&salt, &digest)
            .expect("derive")
            .write_chunks(&mut file, &header, 1, |writer| writer.push(b"x"))
            .expect("seal");
        drop(file);
        assert_eq!(store.get(&digest), Err(Error::SourceDigestMismatch));
    }

    fn child(test: &str, directory: &Path) -> Command {
        let mut command = Command::new(env::current_exe().expect("test binary"));
        command
            .arg(test)
            .arg("--nocapture")
            .env("LB_SOURCE_TEST_DIR", directory);
        command
    }

    fn wait_until(mut done: impl FnMut() -> bool) {
        let start = Instant::now();
        while !done() {
            assert!(start.elapsed() < Duration::from_secs(30), "child process timeout");
            thread::sleep(Duration::from_millis(1));
        }
    }

    #[test]
    fn eight_concurrent_source_writers() {
        let text = b"binary\0source\xff".repeat(256 * 1024);
        if let Some(path) = env::var_os("LB_SOURCE_TEST_DIR") {
            let path = PathBuf::from(path);
            let store = SourceStore::new(&path, &KEY);
            let index = env::var("LB_SOURCE_WRITER").expect("writer number");
            fs::write(path.join(&index), []).expect("signal ready");
            wait_until(|| path.join("go").exists());
            let digest = store.put(&text).expect("concurrent put");
            assert_eq!(store.get(&digest).expect("concurrent get"), text);
            assert_eq!(store.put(&text), Ok(digest));
            return;
        }

        let directory = tempfile::tempdir().expect("cache");
        let path = directory.path();
        let mut children: Vec<Child> = (0..8)
            .map(|id| {
                child("eight_concurrent_source_writers", path)
                    .env("LB_SOURCE_WRITER", id.to_string())
                    .spawn()
                    .expect("writer")
            })
            .collect();
        wait_until(|| (0..8).all(|id| path.join(id.to_string()).exists()));
        fs::write(path.join("go"), []).expect("start writers");
        for (index, process) in children.iter_mut().enumerate() {
            assert!(process.wait().expect("wait for writer").success());
            fs::remove_file(path.join(index.to_string())).expect("remove signal");
        }
        fs::remove_file(path.join("go")).expect("remove start");
        assert_eq!(fs::read_dir(path).expect("list store").count(), 1);
        let store = SourceStore::new(path, &KEY);
        let digest = Sha256::digest(&text).into();
        assert_eq!(store.get(&digest).expect("read final file"), text);
        eprintln!("8 processes, one verified source, no temporary files");
    }

    #[test]
    fn killed_during_source_put() {
        if let Some(path) = env::var_os("LB_SOURCE_TEST_DIR") {
            let path = PathBuf::from(path);
            let mut block = vec![0; 1024 * 1024];
            getrandom::fill(&mut block).expect("random input");
            let text = block.repeat(32);
            fs::write(path.join("digest"), Sha256::digest(&text)).expect("signal digest");
            SourceStore::new(&path, &KEY).put(&text).expect("put");
            panic!("parent missed the write");
        }

        let directory = tempfile::tempdir().expect("cache");
        let path = directory.path();
        let store = SourceStore::new(path, &KEY);
        let old = store.put(b"already committed").expect("put old source");
        let mut writer = child("killed_during_source_put", path).spawn().expect("child");
        wait_until(|| {
            assert!(writer.try_wait().expect("writer state").is_none());
            fs::read_dir(path).expect("list cache").flatten().any(|entry| {
                entry.file_name().to_string_lossy().starts_with(TEMP_PREFIX)
                    && entry.metadata().is_ok_and(|metadata| metadata.len() > 1024 * 1024)
            })
        });
        writer.kill().expect("kill writing process");
        assert!(!writer.wait().expect("wait for killed writer").success());
        let digest = fs::read(path.join("digest"))
            .expect("digest")
            .try_into()
            .expect("32 bytes");
        fs::remove_file(path.join("digest")).expect("remove signal");
        let reopened = SourceStore::new(path, &KEY);
        assert_eq!(reopened.get(&digest), Err(Error::SourceIsGone));
        assert_eq!(fs::read_dir(path).expect("before cleanup").count(), 2);
        reopened.forget_all_but(&HashSet::from([old])).expect("startup sweep");
        assert_eq!(fs::read_dir(path).expect("after cleanup").count(), 1);
        assert_eq!(reopened.get(&old).expect("read old source"), b"already committed");
        eprintln!("killed writer after >1 MiB, source missing, previous source intact, temporary file swept");
    }
}
