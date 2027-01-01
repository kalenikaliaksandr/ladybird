/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

use std::path::{Path, PathBuf};

use ak::Utf16String;

use super::record::Bytes;
use super::store::RecordOfFile;
use super::{
    Build, EntryOfFrame, EntryOfPage, MissedEvent, OfSite, PageRecord, ResponseHeader, SessionStorageItem, Store,
    StoredPage, StoredPort, StoredWorker, WorkerRecord,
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
        let (store, pages, _) = self.open_with_workers_as(commit);
        (store, pages)
    }

    fn open_with_workers(&self) -> (Store, Vec<StoredPage>, Vec<StoredWorker>) {
        self.open_with_workers_as("commit")
    }

    fn open_with_workers_as(&self, commit: &str) -> (Store, Vec<StoredPage>, Vec<StoredWorker>) {
        let build = Build {
            release: "1.0".to_string(),
            commit: commit.to_string(),
            committed_at: 5,
        };
        let (store, pages, workers) = Store::open(&self.pages(), &self.0.join("secret"), build).unwrap();
        invalidate_outdated_records(&store);
        (store, pages, workers)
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

fn invalidate_outdated_records(store: &Store) {
    if let Some(records) = store.outdated_records_for_thread() {
        records.invalidate_and_remove();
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
        history_entry: EntryOfPage {
            id: text("an entry"),
            key: text("its key"),
            keys_of_document: vec![text("that of the one before it"), text("its key")],
            classic_history_api_state: Bytes(b"a state".to_vec()),
            navigation_api_state: Bytes(b"another state".to_vec()),
            scroll_restoration_is_manual: true,
        },
        page_file_size: page.len() as u64,
        page_key: Bytes(vec![7; 32]),
        response_status: 200,
        response_headers: vec![ResponseHeader {
            name: Bytes(b"content-type".to_vec()),
            value: Bytes(b"text/html;\xff".to_vec()),
        }],
        environment_id: text("an environment"),
        scope_of_service_worker: Some(text("https://example.com/")),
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
            creation_url_of_document: text("https://example.com/frame"),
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
        script_may_close_tab: true,
        asks_before_it_closes: true,
        ports: vec![port()],
        shared_workers: vec![],
    }
}

fn port() -> StoredPort {
    StoredPort {
        number: 3,
        link: u64::MAX,
        messages: vec![Bytes(vec![]), Bytes(b"one\xff".to_vec())],
    }
}

const PAGE: &[u8] = b"a sealed page";

fn write_record<T: RecordOfFile>(store: &mut Store, number: u8, record: &T) {
    store.record_of(&name(number), record).unwrap().write(false).unwrap();
    store.did_write_record(&name(number)).unwrap();
}

fn keep(directory: &Directory, store: &mut Store, number: u8, tab: i64) -> PageRecord {
    let record = record(tab, PAGE);
    std::fs::write(directory.file(&name(number), "page"), PAGE).unwrap();
    write_record(store, number, &record);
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

fn keep_worker(directory: &Directory, store: &mut Store, number: u8, owners: &[u8]) -> WorkerRecord {
    let text = Utf16String::from_utf8;
    let record = WorkerRecord {
        owners: owners.iter().map(|&owner| Bytes(name(owner).into_bytes())).collect(),
        file_size: PAGE.len() as u64,
        key: Bytes(vec![8; 32]),
        open_broadcast_channels: vec![OfSite {
            storage_key: text("https://example.com"),
            name: text("a channel"),
        }],
        open_databases: vec![OfSite {
            storage_key: text("https://example.com"),
            name: text("a database"),
        }],
        storage_key: text("https://example.com"),
        url: text("https://example.com/worker.js"),
        name: Utf16String::from_utf16(&[0xD800]),
        top_level_site: Some(text("https://example.com")),
        has_cross_site_ancestor: true,
        is_module: true,
        credentials: text("same-origin"),
        extended_lifetime: false,
        is_secure_context: true,
        had_session_cookies: true,
        response_url: text("https://example.com/redirected.js"),
        response_status: 200,
        response_headers: vec![],
        time_origin: 1.5,
        ports: vec![port()],
    };
    std::fs::write(directory.file(&name(number), "page"), PAGE).unwrap();
    write_record(store, number, &record);
    record
}

fn keep_page_with_worker(directory: &Directory, store: &mut Store, number: u8, worker: u8, had_user_edits: bool) {
    let mut record = keep(directory, store, number, i64::from(number));
    record.shared_workers = vec![Bytes(name(worker).into_bytes())];
    record.had_user_edits = had_user_edits;
    write_record(store, number, &record);
}

#[test]
fn a_shared_worker_is_kept_for_its_pages() {
    let directory = Directory::new();
    let (mut store, _) = directory.open();
    keep_page_with_worker(&directory, &mut store, 1, 9, false);
    keep_page_with_worker(&directory, &mut store, 2, 9, false);
    let mut kept = keep_worker(&directory, &mut store, 9, &[1, 2, 3]);
    drop(store);

    // The third page is gone, so it is closed for the worker.
    kept.owners.pop();
    let (mut store, pages, workers) = directory.open_with_workers();
    assert_eq!((pages.len(), workers.len()), (2, 1));
    assert_eq!((&workers[0].name, &workers[0].record), (&name(9), &kept));

    // A worker without a page is nothing.
    store.remove(&name(1));
    store.remove(&name(2));
    drop(store);
    assert_eq!(directory.open_with_workers().2.len(), 0);
    assert_eq!(directory.files(), Vec::<String>::new());
}

#[test]
fn only_a_page_with_what_the_user_typed_goes_on_without_its_shared_worker() {
    let directory = Directory::new();
    let (mut store, _) = directory.open();
    keep_page_with_worker(&directory, &mut store, 1, 8, false);
    keep_page_with_worker(&directory, &mut store, 2, 9, false);
    keep_page_with_worker(&directory, &mut store, 3, 9, true);
    keep_worker(&directory, &mut store, 8, &[1]);
    keep_worker(&directory, &mut store, 9, &[2, 3]);
    store.remove(&name(9));
    drop(store);
    let (_, pages, workers) = directory.open_with_workers();
    let mut tabs: Vec<_> = pages.iter().map(|page| page.record.tab).collect();
    tabs.sort_unstable();
    assert_eq!(tabs, [1, 3]);
    assert_eq!(workers.len(), 1);
    assert_eq!(directory.files().len(), 6);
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

fn files_of(number: u8, extension_of_record: &str) -> [String; 2] {
    ["page", extension_of_record].map(|extension| format!("{}.{extension}", name(number)))
}

#[test]
fn a_page_that_did_not_get_back_is_not_tried_again() {
    let directory = Directory::new();
    let (mut store, _) = directory.open();
    for number in [1, 2] {
        let mut record = keep(&directory, &mut store, number, 10 * i64::from(number));
        record.had_user_edits = false;
        write_record(&mut store, number, &record);
        store.did_start_to_return(&name(number)).unwrap();
    }
    store.did_return(&name(2)).unwrap();
    drop(store);

    let (_, pages) = directory.open();
    assert_eq!(pages.iter().map(|page| page.record.tab).collect::<Vec<_>>(), [20]);
    assert_eq!(directory.files(), files_of(2, "record"));
}

#[test]
fn a_page_with_what_the_user_typed_is_tried_once_more() {
    let directory = Directory::new();
    let (mut store, _) = directory.open();
    let mut record = keep(&directory, &mut store, 1, 10);
    store.did_start_to_return(&name(1)).unwrap();
    drop(store);

    // NB: A run that does not show the page does not count.
    assert_eq!(directory.open().1.len(), 1);
    let (mut store, _) = directory.open();
    record.was_visible = true;
    write_record(&mut store, 1, &record);
    assert_eq!(directory.files(), files_of(1, "returning"));

    // NB: Nor does a renderer that did not get to the page.
    store.did_start_to_return(&name(1)).unwrap();
    store.did_return(&name(1)).unwrap();
    drop(store);

    let (mut store, pages) = directory.open();
    assert_eq!(pages[0].record, record);
    store.did_start_to_return(&name(1)).unwrap();
    drop(store);
    assert_eq!(directory.open().1.len(), 0);
}

#[test]
fn a_record_that_is_written_while_its_page_returns_does_not_make_it_a_page_at_rest() {
    let directory = Directory::new();
    let (mut store, _) = directory.open();
    let mut record = keep(&directory, &mut store, 1, 10);
    store.did_start_to_return(&name(1)).unwrap();
    record.was_visible = true;
    write_record(&mut store, 1, &record);
    assert_eq!(directory.files(), files_of(1, "returning"));
    store.did_return(&name(1)).unwrap();
    assert_eq!(directory.open().1[0].record, record);

    // NB: The page is back, or the run ends, before the store hears that the record is written.
    for is_back in [true, false] {
        let (mut store, _) = directory.open();
        store.did_start_to_return(&name(1)).unwrap();
        record.was_visible = !record.was_visible;
        store.record_of(&name(1), &record).unwrap().write(false).unwrap();
        if is_back {
            store.did_return(&name(1)).unwrap();
            store.did_write_record(&name(1)).unwrap();
            assert_eq!(directory.files(), files_of(1, "record"));
            assert_eq!(directory.open().1[0].record, record);
        } else {
            assert_eq!(directory.open().1[0].record, record);
            assert_eq!(directory.files(), files_of(1, "returning"));
        }
    }
}

#[test]
fn an_outdated_record_is_not_believed_if_its_old_name_comes_back() {
    let directory = Directory::new();
    let (mut store, _) = directory.open();
    keep(&directory, &mut store, 1, 10);
    keep(&directory, &mut store, 2, 20);
    let files = directory.files();
    for file in &files {
        std::fs::hard_link(directory.pages().join(file), directory.0.join(file)).unwrap();
    }
    store.outdate(&name(1));
    store.did_start_to_return(&name(2)).unwrap();
    store.remove(&name(2));
    assert_eq!(directory.files().len(), 3);
    invalidate_outdated_records(&store);
    assert_eq!(directory.files(), [format!("{}.page", name(1))]);
    drop(store);

    for file in &files {
        std::fs::rename(directory.0.join(file), directory.pages().join(file)).unwrap();
    }
    assert_eq!(directory.open().1.len(), 0);
    assert_eq!(directory.files(), Vec::<String>::new());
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
    let start_of_container = whole.windows(6).position(|bytes| bytes == b"LBPAGE").unwrap();
    assert_eq!(find_after(&whole[start_of_container..]), 0, "no salt");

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
fn a_record_that_is_written_again_is_sealed_with_another_key() {
    let directory = Directory::new();
    let (mut store, _) = directory.open();
    let page = keep(&directory, &mut store, 1, 10);
    let worker = keep_worker(&directory, &mut store, 2, &[1]);

    // What is sealed is the same each time, so it only looks different if the key stream is another one.
    let end_of_only_chunk = |number: u8, extension: &str| {
        let file = std::fs::read(directory.file(&name(number), extension)).unwrap();
        let (chunk, _tag) = file.split_last_chunk::<16>().unwrap();
        *chunk.last_chunk::<64>().unwrap()
    };
    let page_before = end_of_only_chunk(1, "record");
    let worker_before = end_of_only_chunk(2, "worker");
    write_record(&mut store, 1, &page);
    write_record(&mut store, 2, &worker);
    assert_ne!(end_of_only_chunk(1, "record"), page_before);
    assert_ne!(end_of_only_chunk(2, "worker"), worker_before);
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
