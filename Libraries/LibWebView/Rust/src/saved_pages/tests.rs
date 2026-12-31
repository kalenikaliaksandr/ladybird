/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

use std::path::{Path, PathBuf};

use ak::Utf16String;

use super::record::Bytes;
use super::{
    Build, EntryOfFrame, MissedEvent, OfSite, PageRecord, ResponseHeader, SessionStorageItem, Store, StoredPage,
};

struct Directory(PathBuf);

impl Directory {
    fn new() -> Self {
        let mut random = [0; 8];
        ak::fill_with_random(&mut random);
        let path = std::env::temp_dir().join(format!("saved-pages-{:016x}", u64::from_ne_bytes(random)));
        std::fs::create_dir(&path).unwrap();
        Self(path)
    }

    fn pages(&self) -> PathBuf {
        self.0.join("SavedPages")
    }

    fn file(&self, name: &str, extension: &str) -> PathBuf {
        self.pages().join(format!("{name}.{extension}"))
    }

    fn open(&self) -> (Store, Vec<StoredPage>) {
        self.open_as("commit")
    }

    fn open_as(&self, commit: &str) -> (Store, Vec<StoredPage>) {
        let build = Build {
            release: "1.0".to_string(),
            commit: commit.to_string(),
            committed_at: 5,
        };
        Store::open(&self.pages(), &self.0.join("secret"), build).unwrap()
    }

    fn files(&self) -> Vec<String> {
        let entries = std::fs::read_dir(self.pages()).unwrap();
        let mut names: Vec<_> = entries
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        names
    }
}

impl Drop for Directory {
    fn drop(&mut self) {
        std::fs::remove_dir_all(&self.0).unwrap();
    }
}

fn name(number: u8) -> String {
    format!("{number:032x}")
}

fn record(tab: i64, page: &[u8]) -> PageRecord {
    let text = Utf16String::from_utf8;
    PageRecord {
        tab,
        history_entry: text("an entry"),
        page_file_size: page.len() as u64,
        page_key: Bytes(vec![7; 32]),
        response_status: 200,
        response_headers: vec![ResponseHeader {
            name: Bytes(b"content-type".to_vec()),
            value: Bytes(b"text/html;\xff".to_vec()),
        }],
        environment_id: text("an environment"),
        is_controlled_by_service_worker: true,
        had_session_cookies: true,
        url: text("https://example.com/page?query#fragment"),
        creation_url: text("https://example.com/"),
        storage_key: text("https://example.com"),
        indexed_db: text(""),
        local_storage: text("a digest"),
        session_storage: vec![SessionStorageItem {
            key: text("key"),
            value: Utf16String::from_utf16(&[0xD800, 0x20AC]),
        }],
        entries_of_frames: vec![EntryOfFrame {
            id: text("an entry of a frame"),
            request_referrer: text("https://example.com/page"),
            request_referrer_policy: text("origin"),
            initiator_origin: Some(text("https://example.com")),
            about_base_url: None,
            has_policy_container: false,
            ever_populated: true,
        }],
        observed_local_storage: vec![text("https://example.com"), text("https://frame.example")],
        usable_blob_urls: vec![text("blob:https://example.com/a-uuid")],
        observes_cookies: true,
        open_broadcast_channels: vec![OfSite {
            storage_key: text("https://example.com"),
            name: Utf16String::from_utf16(&[0x20AC, 0xDC00]),
        }],
        open_broadcast_channels_of_workers: vec![OfSite {
            storage_key: text("https://example.com"),
            name: text("a channel"),
        }],
        open_databases: vec![OfSite {
            storage_key: text("https://frame.example"),
            name: text(""),
        }],
        missed_events: vec![
            MissedEvent::LocalStorageChanged {
                storage_key: text("https://example.com"),
                key: Some(text("key")),
                old_value: None,
                new_value: Some(text("")),
                url: text("https://example.com/other"),
            },
            MissedEvent::Message {
                message: Bytes(vec![1, 0, 255]),
            },
        ],
        was_visible: false,
        had_system_focus: true,
        had_user_edits: true,
    }
}

const PAGE: &[u8] = b"a sealed page";

fn keep(directory: &Directory, store: &mut Store, number: u8, tab: i64) -> PageRecord {
    let record = record(tab, PAGE);
    std::fs::write(directory.file(&name(number), "page"), PAGE).unwrap();
    store.record_of(&name(number), &record).unwrap().write().unwrap();
    store.did_write_record(&name(number));
    record
}

#[test]
fn a_later_run_finds_what_was_kept() {
    let directory = Directory::new();
    let (mut store, pages) = directory.open();
    assert!(pages.is_empty());
    let kept = keep(&directory, &mut store, 1, 10);
    drop(store);

    for _ in 0..2 {
        let (_, pages) = directory.open();
        assert_eq!(pages.len(), 1);
        assert_eq!((&pages[0].name, &pages[0].record), (&name(1), &kept));
    }
}

#[test]
fn files_without_their_counterpart_go() {
    let directory = Directory::new();
    let (mut store, _) = directory.open();
    keep(&directory, &mut store, 1, 10);
    keep(&directory, &mut store, 2, 20);
    std::fs::write(directory.file(&name(3), "page"), PAGE).unwrap();
    std::fs::write(directory.file(&name(4), "partial"), b"half a record").unwrap();
    std::fs::remove_file(directory.file(&name(2), "page")).unwrap();
    std::fs::write(directory.pages().join("README"), b"not ours").unwrap();
    drop(store);

    let (_, pages) = directory.open();
    assert_eq!(pages.len(), 1);
    let ours = [format!("{}.page", name(1)), format!("{}.record", name(1))];
    assert_eq!(directory.files(), [&ours[..], &["README".to_string()]].concat());
}

#[test]
fn a_page_that_did_not_get_back_is_not_tried_again() {
    let directory = Directory::new();
    let (mut store, _) = directory.open();
    keep(&directory, &mut store, 1, 10);
    keep(&directory, &mut store, 2, 20);
    store.did_start_to_return(&name(1)).unwrap();
    store.did_start_to_return(&name(2)).unwrap();
    store.did_return(&name(2)).unwrap();
    drop(store);

    let (_, pages) = directory.open();
    assert_eq!(pages.iter().map(|page| page.record.tab).collect::<Vec<_>>(), [20]);
    assert_eq!(
        directory.files(),
        [format!("{}.page", name(2)), format!("{}.record", name(2))]
    );
}

#[test]
fn damaged_and_foreign_records_are_not_used() {
    let directory = Directory::new();
    let (mut store, _) = directory.open();
    keep(&directory, &mut store, 1, 10);
    drop(store);
    let path = directory.file(&name(1), "record");
    let whole = std::fs::read(&path).unwrap();
    let page = std::fs::read(directory.file(&name(1), "page")).unwrap();

    let find_after = |contents: &[u8]| {
        std::fs::write(&path, contents).unwrap();
        std::fs::write(directory.file(&name(1), "page"), &page).unwrap();
        directory.open().1.len()
    };
    assert_eq!(find_after(&whole), 1);
    for at in 0..whole.len() {
        let mut damaged = whole.clone();
        damaged[at] ^= 0x10;
        assert_eq!(find_after(&damaged), 0, "byte {at}");
    }
    for length in 0..whole.len() {
        assert_eq!(find_after(&whole[..length]), 0, "length {length}");
    }

    // The record of one page is not that of another.
    std::fs::write(directory.file(&name(2), "record"), &whole).unwrap();
    std::fs::write(directory.file(&name(2), "page"), &page).unwrap();
    assert_eq!(find_after(&whole), 1);

    assert_eq!(directory.open_as("another commit").1.len(), 0);
    assert_eq!(directory.files(), Vec::<String>::new());

    assert_eq!(find_after(&whole), 1);
    std::fs::remove_file(directory.0.join("secret")).unwrap();
    assert_eq!(directory.open().1.len(), 0);
}

#[test]
fn the_newest_page_of_a_tab_counts() {
    let directory = Directory::new();
    let (mut store, _) = directory.open();
    keep(&directory, &mut store, 1, 10);
    keep(&directory, &mut store, 2, 10);
    keep(&directory, &mut store, 3, 30);
    drop(store);
    assert_eq!(directory.open().1.len(), 2);
    assert_eq!(directory.files().len(), 4);
}

#[cfg(unix)]
#[test]
fn only_the_owner_can_read_them() {
    use std::os::unix::fs::PermissionsExt;
    let directory = Directory::new();
    let (mut store, _) = directory.open();
    keep(&directory, &mut store, 1, 10);
    let mode = |path: &Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode(&directory.pages()), 0o700);
    assert_eq!(mode(&directory.file(&name(1), "record")), 0o600);
    assert_eq!(mode(&directory.0.join("secret")), 0o600);
}
