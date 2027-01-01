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
//! | `NAME.returning` | the same record while the page is on its way back. If the browser ends meanwhile, the page may be why, so only one with what the user typed is tried again |
//! | `NAME.last-try` | the same record while such a page is on its way back again. After that it is not tried again either |
//! | `NAME.worker` | the record of a shared worker, whose own file is a `NAME.page` as well |
//! | `NAME.outdated` | a record of any page that is about to go, under a name of its own |
//!
//! There is no index: a start reads every record. A name is never used twice, but a record is written again when its page
//! missed something. So each record starts with a salt, which its key depends on.

use std::collections::{HashMap, HashSet};
use std::fs::{File, OpenOptions};
use std::io::{self, ErrorKind, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use libcrypto_rust::{ShaHashKind, hkdf_derive_key};
use libsnapshot_rust::container::{self, Header};

use super::record::{PageRecord, Record, WorkerRecord};
use crate::web_extensions::profile_files::sync_directory;

/// Older pages come from tabs that nobody missed, and the sites that they belong to have moved on.
const MAXIMUM_AGE_IN_SECONDS: u64 = 60 * 24 * 60 * 60;
const SECRET_SIZE: usize = 32;
const START_OF_RECORD: &[u8; 6] = b"LBREC\x01";
const SALT_SIZE: usize = 32;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Build {
    pub release: String,
    pub commit: String,
    /// In seconds since the Unix epoch.
    pub committed_at: u64,
}

/// What an earlier run left.
#[derive(Debug, PartialEq, Eq)]
pub struct Stored<T> {
    pub name: String,
    pub saved_at: u64,
    pub record: T,
}

pub type StoredPage = Stored<PageRecord>;
pub type StoredWorker = Stored<WorkerRecord>;

/// A record that says how large the file is that belongs to it.
pub trait RecordOfFile: Record {
    const EXTENSION: &'static str;

    fn file_size(&self) -> u64;
}

impl RecordOfFile for PageRecord {
    const EXTENSION: &'static str = "record";

    fn file_size(&self) -> u64 {
        self.page_file_size
    }
}

impl RecordOfFile for WorkerRecord {
    const EXTENSION: &'static str = "worker";

    fn file_size(&self) -> u64 {
        self.file_size
    }
}

/// How far a page got on its way back from its file. The name of its record says so to the next run.
#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum Return {
    #[default]
    None,
    HasStarted,
    /// An earlier run ended in the middle of it.
    WasCutOff,
    HasStartedAgain,
}

impl Return {
    const EXTENSIONS: [&'static str; 3] = ["record", "returning", "last-try"];

    fn extension_of_record(self) -> &'static str {
        match self {
            Self::None => "record",
            Self::HasStarted | Self::WasCutOff => "returning",
            Self::HasStartedAgain => "last-try",
        }
    }

    fn once_started(self) -> Self {
        if self == Self::WasCutOff {
            Self::HasStartedAgain
        } else {
            Self::HasStarted
        }
    }

    fn once_ended(self) -> Self {
        if self == Self::HasStartedAgain {
            Self::WasCutOff
        } else {
            Self::None
        }
    }
}

pub struct Store {
    directory: PathBuf,
    build: Build,
    /// What the keys of records are derived from. It is of the profile, and in a file that only its owner may read.
    secret: [u8; SECRET_SIZE],
    /// The pages and the workers that have a record.
    kept: HashMap<String, Return>,
    outdated: OutdatedRecords,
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

/// Writes a file that is there as a whole or not at all. If that is to last through a power failure, it can take a while.
fn write_whole(path: &Path, waits_for_disk: bool, write: impl FnOnce(&mut File) -> io::Result<()>) -> io::Result<()> {
    let temporary = path.with_extension("partial");
    remove_file(&temporary)?;
    let mut file = create_new_file(&temporary)?;
    let written = write(&mut file).and_then(|()| if waits_for_disk { file.sync_all() } else { Ok(()) });
    drop(file);
    written
        .and_then(|()| std::fs::rename(&temporary, path))
        .inspect_err(|_| drop(std::fs::remove_file(&temporary)))?;
    if waits_for_disk {
        sync_directory(path.parent().unwrap_or(Path::new(".")))?;
    }
    Ok(())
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
    write_whole(path, true, |file| file.write_all(&secret))?;
    Ok(secret)
}

fn is_name(name: &str) -> bool {
    name.len() == 32 && name.bytes().all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

/// A record that is yet to be written, for which any thread will do.
pub struct UnwrittenRecord {
    path: PathBuf,
    salt: [u8; SALT_SIZE],
    key: [u8; 32],
    header: Header,
    body: Vec<u8>,
}

impl UnwrittenRecord {
    /// A record that a power failure cuts off can't be read, so its page is not used.
    pub fn write(self, waits_for_disk: bool) -> io::Result<()> {
        write_whole(&self.path, waits_for_disk, |file| {
            file.write_all(START_OF_RECORD)?;
            file.write_all(&self.salt)?;
            container::write(file, &self.key, &self.header, &self.body).map_err(|error| failed(&error))
        })
    }
}

#[derive(Default)]
struct Outdated {
    paths: Vec<PathBuf>,
    a_thread_is_at_it: bool,
}

/// Records that no later run may believe, for which any thread will do.
#[derive(Clone, Default)]
pub struct OutdatedRecords(Arc<Mutex<Outdated>>);

impl OutdatedRecords {
    fn add(&self, path: PathBuf) {
        self.0.lock().unwrap().paths.push(path);
    }

    /// Makes them invalid, and those that come meanwhile. A power failure can bring back the name that a file had, but not
    /// what was in it. This can take the disk a while.
    pub fn invalidate_and_remove(&self) {
        loop {
            let paths = {
                let mut outdated = self.0.lock().unwrap();
                outdated.a_thread_is_at_it = !outdated.paths.is_empty();
                std::mem::take(&mut outdated.paths)
            };
            if paths.is_empty() {
                return;
            }
            for path in &paths {
                // NB: Some file systems do not write a file out that is removed already.
                for result in [invalidate_record(path), remove_file(path)] {
                    if let Err(error) = result {
                        ak::dbgln!("Unable to remove the record of a saved page: {error}");
                    }
                }
            }
        }
    }
}

fn invalidate_record(path: &Path) -> io::Result<()> {
    let mut file = OpenOptions::new().write(true).open(path)?;
    file.write_all(b"outdated")?;
    file.sync_data()
}

fn failed(error: &container::Error) -> io::Error {
    io::Error::other(format!("{error:?}"))
}

impl Store {
    /// Opens the directory for the browser that has the profile for itself. What is in there and can't be used goes: files
    /// without their counterpart, pages of another build, old ones, and what a run that ended in the middle left.
    pub fn open(
        directory: &Path,
        secret: &Path,
        build: Build,
    ) -> io::Result<(Self, Vec<StoredPage>, Vec<StoredWorker>)> {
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
            outdated: OutdatedRecords::default(),
        };
        let names = store.names_by_extension()?;
        let names_with = |extension: &str| names.get(extension).map(Vec::as_slice).unwrap_or_default();
        // NB: A page that was on its way back has two records if the run ended before the newer one got its last name.
        let (cut_off, at_rest): (Vec<_>, Vec<_>) = names_with("record")
            .iter()
            .cloned()
            .partition(|name| names_with("returning").contains(name));
        for name in &cut_off {
            std::fs::rename(store.path(name, "record"), store.path(name, "returning"))?;
        }
        let mut pages = store.read_records::<PageRecord>(names_with("returning"), "returning", Return::WasCutOff);
        // NB: What the user typed is worth one more try.
        store.retain(&mut pages, |page| page.record.had_user_edits);
        pages.extend(store.read_records::<PageRecord>(&at_rest, PageRecord::EXTENSION, Return::None));
        let mut workers = store.read_records::<WorkerRecord>(
            names_with(WorkerRecord::EXTENSION),
            WorkerRecord::EXTENSION,
            Return::None,
        );
        for name in names_with("outdated") {
            store.outdated.add(store.path(name, "outdated"));
        }
        for extension in Return::EXTENSIONS.into_iter().chain([WorkerRecord::EXTENSION]) {
            for name in names_with(extension) {
                if !store.kept.contains_key(name) {
                    store.outdate_file(name, extension)?;
                }
            }
        }
        for extension in ["page", "partial"] {
            for name in names_with(extension) {
                if !store.kept.contains_key(name) || extension == "partial" {
                    remove_file(&store.path(name, extension))?;
                }
            }
        }
        // NB: Two pages of one tab mean that the browser ended between writing the newer one and removing the older.
        pages.sort_by_key(|page| core::cmp::Reverse(page.saved_at));
        let mut tabs = HashSet::new();
        store.retain(&mut pages, |page| tabs.insert(page.record.tab));

        let names: HashSet<_> = workers.iter().map(|worker| worker.name.clone().into_bytes()).collect();
        // NB: A page with what the user typed goes on without its shared worker.
        store.retain(&mut pages, |page| {
            page.record.had_user_edits || page.record.shared_workers.iter().all(|name| names.contains(&name.0))
        });
        let names: HashSet<_> = pages.iter().map(|page| page.name.clone().into_bytes()).collect();
        for worker in &mut workers {
            worker.record.owners.retain(|name| names.contains(&name.0));
        }
        store.retain(&mut workers, |worker| !worker.record.owners.is_empty());
        Ok((store, pages, workers))
    }

    fn retain<T>(&mut self, all: &mut Vec<Stored<T>>, mut is_used: impl FnMut(&Stored<T>) -> bool) {
        all.retain(|one| {
            let is_used = is_used(one);
            if !is_used {
                self.remove(&one.name);
            }
            is_used
        });
    }

    fn read_records<T: RecordOfFile>(&mut self, names: &[String], extension: &str, state: Return) -> Vec<Stored<T>> {
        let mut all = Vec::new();
        for name in names {
            match self.read_record::<T>(name, extension) {
                Ok(one) => {
                    self.kept.insert(name.clone(), state);
                    all.push(one);
                }
                Err(why) => ak::dbgln!("A saved page of an earlier run is not used: {why}"),
            }
        }
        all
    }

    fn path(&self, name: &str, extension: &str) -> PathBuf {
        self.directory.join(format!("{name}.{extension}"))
    }

    fn names_by_extension(&self) -> io::Result<HashMap<String, Vec<String>>> {
        let mut names = HashMap::<String, Vec<String>>::new();
        for entry in std::fs::read_dir(&self.directory)? {
            let file_name = entry?.file_name();
            if let Some((name, extension)) = file_name.to_str().and_then(|name| name.split_once('.'))
                && is_name(name)
            {
                names.entry(extension.to_string()).or_default().push(name.to_string());
            }
        }
        Ok(names)
    }

    /// A key of its own for each time that a record is written, since two files must not be sealed with one.
    fn key_of_record(&self, name: &str, salt: &[u8; SALT_SIZE]) -> io::Result<[u8; 32]> {
        let purpose = [b"ladybird record of a saved page v2", name.as_bytes()].concat();
        hkdf_derive_key(ShaHashKind::Sha256, &self.secret, salt, &purpose, 32)
            .ok()
            .and_then(|key| <[u8; 32]>::try_from(&key[..]).ok())
            .ok_or_else(|| io::Error::other("no key for the record"))
    }

    fn read_record<T: RecordOfFile>(&self, name: &str, extension: &str) -> Result<Stored<T>, String> {
        let mut file = File::open(self.path(name, extension)).map_err(|error| error.to_string())?;
        let mut start = [0; START_OF_RECORD.len() + SALT_SIZE];
        file.read_exact(&mut start).map_err(|error| error.to_string())?;
        let salt = start
            .strip_prefix(START_OF_RECORD)
            .and_then(|salt| salt.try_into().ok())
            .ok_or("its record does not start as one")?;
        let key = self.key_of_record(name, salt).map_err(|error| error.to_string())?;
        let (header, body) =
            container::read_whole(&mut file, &key).map_err(|error| format!("its record can't be read: {error:?}"))?;
        // FIXME: Read the pages of other builds once every difference between two builds is found by comparing them.
        if (&header.release, &header.commit) != (&self.build.release, &self.build.commit) {
            return Err(format!("it is of the build {} {}", header.release, header.commit));
        }
        if container::seconds_since_epoch().saturating_sub(header.saved_at) > MAXIMUM_AGE_IN_SECONDS {
            return Err("it is too old".to_string());
        }
        let record = T::from_body(&body)?;
        let size = std::fs::metadata(self.path(name, "page")).map(|page| page.len());
        if size.ok() != Some(record.file_size()) {
            return Err("its file is not the one that was written".to_string());
        }
        Ok(Stored {
            name: name.to_string(),
            saved_at: header.saved_at,
            record,
        })
    }

    /// Makes the record of a page or a worker whose file is on the disk. Once it is written, that lasts beyond this run.
    pub fn record_of<T: RecordOfFile>(&self, name: &str, record: &T) -> io::Result<UnwrittenRecord> {
        let body = record.to_body().map_err(io::Error::other)?;
        let header = Header {
            release: self.build.release.clone(),
            commit: self.build.commit.clone(),
            committed_at: self.build.committed_at,
            saved_at: container::seconds_since_epoch(),
            unpacked_size: body.len() as u64,
        };
        let salt = random();
        Ok(UnwrittenRecord {
            path: self.path(name, T::EXTENSION),
            salt,
            key: self.key_of_record(name, &salt)?,
            header,
            body,
        })
    }

    /// Gives the record the name that it should have by now, since its page may have started to return meanwhile.
    pub fn did_write_record(&mut self, name: &str) -> io::Result<()> {
        let extension = self.kept.entry(name.to_string()).or_default().extension_of_record();
        if extension == PageRecord::EXTENSION {
            return Ok(());
        }
        std::fs::rename(self.path(name, PageRecord::EXTENSION), self.path(name, extension))
    }

    fn change_return(&mut self, name: &str, change: impl Fn(Return) -> Return) -> io::Result<()> {
        let Some(&before) = self.kept.get(name).filter(|&&before| change(before) != before) else {
            return Ok(());
        };
        let now = change(before);
        let [old_path, new_path] = [before, now].map(|one| self.path(name, one.extension_of_record()));
        // NB: What is there already is a newer record.
        if new_path.exists() {
            remove_file(&old_path)?;
        } else {
            std::fs::rename(old_path, new_path)?;
        }
        self.kept.insert(name.to_string(), now);
        Ok(())
    }

    /// Notes that the page is on its way back, in case this run ends of it.
    pub fn did_start_to_return(&mut self, name: &str) -> io::Result<()> {
        self.change_return(name, Return::once_started)
    }

    /// Notes that the page is back, or in its file again.
    pub fn did_return(&mut self, name: &str) -> io::Result<()> {
        self.change_return(name, Return::once_ended)
    }

    /// Has no later run believe the record of the page or the worker. The file stays, for a record that is right again.
    pub fn outdate(&mut self, name: &str) {
        self.kept.remove(name);
        for extension in Return::EXTENSIONS.into_iter().chain([WorkerRecord::EXTENSION]) {
            if let Err(error) = self.outdate_file(name, extension) {
                ak::dbgln!("Unable to outdate the record of a saved page: {error}");
            }
        }
    }

    // NB: The next record of the page may have the old name before the disk is done with this one.
    fn outdate_file(&self, name: &str, extension: &str) -> io::Result<()> {
        let name_of_its_own = format!("{:032x}", u128::from_ne_bytes(random()));
        let outdated = self.path(&name_of_its_own, "outdated");
        match std::fs::rename(self.path(name, extension), &outdated) {
            Err(error) if error.kind() != ErrorKind::NotFound => return Err(error),
            Err(_) => {}
            Ok(()) => self.outdated.add(outdated),
        }
        Ok(())
    }

    /// None if there are none, or if a thread is at it already.
    pub fn outdated_records_for_thread(&self) -> Option<OutdatedRecords> {
        let mut outdated = self.outdated.0.lock().unwrap();
        if outdated.paths.is_empty() || outdated.a_thread_is_at_it {
            return None;
        }
        outdated.a_thread_is_at_it = true;
        Some(self.outdated.clone())
    }

    pub fn remove(&mut self, name: &str) {
        // NB: The record goes first, as a page without one is nothing.
        self.outdate(name);
        if let Err(error) = remove_file(&self.path(name, "page")) {
            ak::dbgln!("Unable to remove a saved page: {error}");
        }
    }
}
