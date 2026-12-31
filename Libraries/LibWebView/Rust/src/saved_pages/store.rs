/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! The directory with the saved pages.
//!
//! | File | What it is |
//! |---|---|
//! | `NAME.page` | a page, sealed with a key that is in its record |
//! | `NAME.record` | the record of the page. It appears whole, by a rename, once the page is on the disk |
//! | `NAME.returning` | the same record while the page is on its way back. If the browser ends meanwhile, the page may be why, so it is not tried again |
//!
//! There is no index: a start reads every record. A name is never used twice.

use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::io::{self, ErrorKind, Read, Write};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use libcrypto_rust::{ShaHashKind, hkdf_derive_key};
use libsnapshot_rust::container::{self, Header};

use super::record::PageRecord;

/// Older pages come from tabs that nobody missed, and the sites that they belong to have moved on.
const MAXIMUM_AGE_IN_SECONDS: u64 = 60 * 24 * 60 * 60;
const SECRET_SIZE: usize = 32;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Build {
    pub release: String,
    pub commit: String,
    /// In seconds since the Unix epoch.
    pub committed_at: u64,
}

/// A page that an earlier run left.
#[derive(Debug, PartialEq, Eq)]
pub struct StoredPage {
    pub name: String,
    pub saved_at: u64,
    pub record: PageRecord,
}

pub struct Store {
    directory: PathBuf,
    build: Build,
    /// What the keys of records are derived from. It is of the profile, and in a file that only its owner may read.
    secret: [u8; SECRET_SIZE],
    /// The size of each page that has a record, and when it was saved.
    kept: HashMap<String, (u64, u64)>,
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |now| now.as_secs())
}

fn random<const SIZE: usize>() -> [u8; SIZE] {
    let mut bytes = [0; SIZE];
    ak::fill_with_random(&mut bytes);
    bytes
}

fn create_new_file(path: &Path) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    options.open(path)
}

/// Makes the names in the directory last through a power failure.
fn sync_directory(directory: &Path) -> io::Result<()> {
    if cfg!(unix) {
        File::open(directory)?.sync_all()?;
    }
    Ok(())
}

/// Writes a file that is there as a whole or not at all.
fn write_whole(path: &Path, write: impl FnOnce(&mut File) -> io::Result<()>) -> io::Result<()> {
    let temporary = path.with_extension("partial");
    remove_file(&temporary)?;
    let mut file = create_new_file(&temporary)?;
    let written = write(&mut file).and_then(|()| file.sync_all());
    drop(file);
    written
        .and_then(|()| std::fs::rename(&temporary, path))
        .inspect_err(|_| drop(std::fs::remove_file(&temporary)))?;
    sync_directory(path.parent().unwrap_or(Path::new(".")))
}

fn remove_file(path: &Path) -> io::Result<()> {
    match std::fs::remove_file(path) {
        Err(error) if error.kind() != ErrorKind::NotFound => Err(error),
        _ => Ok(()),
    }
}

/// Reads the secret of the profile, or makes one. A secret that is lost makes the records unreadable, and no more.
fn secret_of_profile(path: &Path) -> io::Result<[u8; SECRET_SIZE]> {
    let mut contents = Vec::new();
    match File::open(path) {
        Ok(file) => {
            file.take(SECRET_SIZE as u64 + 1).read_to_end(&mut contents)?;
        }
        Err(error) if error.kind() == ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    if let Ok(secret) = contents.try_into() {
        return Ok(secret);
    }
    let secret = random();
    write_whole(path, |file| file.write_all(&secret))?;
    Ok(secret)
}

fn is_name(name: &str) -> bool {
    name.len() == 32 && name.bytes().all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

fn failed(error: &container::Error) -> io::Error {
    io::Error::other(format!("{error:?}"))
}

impl Store {
    /// Opens the directory for the browser that has the profile for itself. What is in there and can't be used goes: files
    /// without their counterpart, pages of another build, old ones, and what a run that ended in the middle left.
    pub fn open(directory: &Path, secret: &Path, build: Build) -> io::Result<(Self, Vec<StoredPage>)> {
        let mut builder = std::fs::DirBuilder::new();
        builder.recursive(true);
        #[cfg(unix)]
        std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
        builder.create(directory)?;

        let mut store = Self {
            directory: directory.to_owned(),
            build,
            secret: secret_of_profile(secret)?,
            kept: HashMap::new(),
        };
        let mut pages = Vec::new();
        for name in store.names_with("record")? {
            match store.read_record(&name) {
                Ok(page) => pages.push(page),
                Err(why) => ak::dbgln!("A saved page of an earlier run is not used: {why}"),
            }
        }
        for page in &pages {
            let entry = (page.record.page_file_size, page.saved_at);
            store.kept.insert(page.name.clone(), entry);
        }
        for extension in ["record", "returning", "page", "partial"] {
            for name in store.names_with(extension)? {
                if !store.kept.contains_key(&name) || matches!(extension, "returning" | "partial") {
                    remove_file(&store.path(&name, extension))?;
                }
            }
        }
        // NB: Two pages of one tab mean that the browser ended between writing the newer one and removing the older.
        pages.sort_by_key(|page| core::cmp::Reverse(page.saved_at));
        let mut tabs = std::collections::HashSet::new();
        pages.retain(|page| {
            let is_newest = tabs.insert(page.record.tab);
            if !is_newest {
                store.remove(&page.name);
            }
            is_newest
        });
        Ok((store, pages))
    }

    fn path(&self, name: &str, extension: &str) -> PathBuf {
        self.directory.join(format!("{name}.{extension}"))
    }

    fn names_with(&self, extension: &str) -> io::Result<Vec<String>> {
        let mut names = Vec::new();
        for entry in std::fs::read_dir(&self.directory)? {
            let path = PathBuf::from(entry?.file_name());
            let name = path.file_stem().and_then(|name| name.to_str());
            if let Some(name) =
                name.filter(|name| is_name(name) && path.extension().is_some_and(|own| own == extension))
            {
                names.push(name.to_string());
            }
        }
        Ok(names)
    }

    /// A key of its own for each record, since two files must not be sealed with one.
    fn key_of_record(&self, name: &str) -> io::Result<[u8; 32]> {
        hkdf_derive_key(
            ShaHashKind::Sha256,
            &self.secret,
            name.as_bytes(),
            b"ladybird record of a saved page v1",
            32,
        )
        .ok()
        .and_then(|key| <[u8; 32]>::try_from(&key[..]).ok())
        .ok_or_else(|| io::Error::other("no key for the record"))
    }

    fn read_record(&self, name: &str) -> Result<StoredPage, String> {
        let mut file = File::open(self.path(name, "record")).map_err(|error| error.to_string())?;
        let key = self.key_of_record(name).map_err(|error| error.to_string())?;
        let mut body = Vec::new();
        let header = container::read(&mut file, &key, |chunk| {
            body.extend_from_slice(chunk);
            Ok(())
        })
        .map_err(|error| format!("its record can't be read: {error:?}"))?;
        // FIXME: Read the pages of other builds once every difference between two builds is found by comparing them.
        if (&header.release, &header.commit) != (&self.build.release, &self.build.commit) {
            return Err(format!("it is of the build {} {}", header.release, header.commit));
        }
        if now().saturating_sub(header.saved_at) > MAXIMUM_AGE_IN_SECONDS {
            return Err("it is too old".to_string());
        }
        let record = PageRecord::from_body(&body)?;
        let size = std::fs::metadata(self.path(name, "page")).map(|page| page.len());
        if size.ok() != Some(record.page_file_size) {
            return Err("its file is not the one that was written".to_string());
        }
        Ok(StoredPage {
            name: name.to_string(),
            saved_at: header.saved_at,
            record,
        })
    }

    pub fn size_of_page(&self, name: &str) -> io::Result<u64> {
        std::fs::metadata(self.path(name, "page")).map(|page| page.len())
    }

    /// Writes the record of a page whose file is on the disk, which has the page last beyond this run. Pages that were
    /// saved before it go until all of them fit into `budget` bytes.
    pub fn keep(&mut self, name: &str, record: &PageRecord, budget: u64) -> io::Result<()> {
        let body = record.to_body().map_err(io::Error::other)?;
        let saved_at = now();
        let header = Header {
            release: self.build.release.clone(),
            commit: self.build.commit.clone(),
            committed_at: self.build.committed_at,
            saved_at,
            unpacked_size: body.len() as u64,
        };
        let key = self.key_of_record(name)?;
        write_whole(&self.path(name, "record"), |file| {
            container::write(file, &key, &header, |output| output.push(&body)).map_err(|error| failed(&error))
        })?;
        self.kept.insert(name.to_string(), (record.page_file_size, saved_at));
        while self.kept.values().map(|(size, _)| size).sum::<u64>() > budget {
            let oldest = self.kept.iter().min_by_key(|(_, (_, saved_at))| *saved_at);
            let oldest = oldest
                .map(|(name, _)| name.clone())
                .expect("there is one that takes the space");
            self.remove(&oldest);
        }
        Ok(())
    }

    /// Notes that the page is on its way back, so that no later start tries it again if this one ends of it.
    pub fn did_start_to_return(&self, name: &str) -> io::Result<()> {
        if !self.kept.contains_key(name) {
            return Ok(());
        }
        std::fs::rename(self.path(name, "record"), self.path(name, "returning"))
    }

    /// Notes that the page is back, and may be tried again.
    pub fn did_return(&self, name: &str) -> io::Result<()> {
        if !self.kept.contains_key(name) {
            return Ok(());
        }
        std::fs::rename(self.path(name, "returning"), self.path(name, "record"))
    }

    pub fn remove(&mut self, name: &str) {
        self.kept.remove(name);
        // NB: The record goes first, as a page without one is nothing.
        for extension in ["record", "returning", "page"] {
            if let Err(error) = remove_file(&self.path(name, extension)) {
                ak::dbgln!("Unable to remove a saved page: {error}");
            }
        }
    }
}
