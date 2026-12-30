/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! Indexed databases, storage areas and caches. Their data is in the browser. A page has its connection to it, which is
//! made again if the data is still what the page knew.

use std::rc::Rc;

use ak::Utf16String;
use libjs_rust::api::Trace;
use libwebcommon_rust::indexed_db::key::{Key, KeyType};

use super::groups::{Group, NOTHING, all_of};
use super::interfaces::{interface, internal};
use super::window::WindowPart;
use super::{JsLoader, JsWriter, Loader, Refusal, Snapshot, SnapshotField, Stage, Wire, Writer, after_insertion};
use crate::bindings::global_object::window_from_global_object;
use crate::bindings::interface::Ref;
use crate::html::storage::{SavedStorage, restore_storage, saved_storages};
use crate::indexed_db::internal::storage::StorageRef;
use crate::service_worker::service_worker_container::{PendingRequestRef, is_under_way};
use crate::web_rtc::rtc_error::RTCError;
use crate::webidl::dom_exception::{AnyDOMException, DOMException};
use crate::webidl::quota_exceeded_error::QuotaExceededError;

pub(super) const GROUP: Group = Group {
    kinds: &[
        interface::<crate::service_worker::cache::Cache>("Cache"),
        interface::<crate::indexed_db::idb_cursor::IDBCursor>("IDBCursor"),
        interface::<crate::indexed_db::idb_cursor_with_value::IDBCursorWithValue>("IDBCursorWithValue"),
        interface::<crate::indexed_db::idb_database::IDBDatabase>("IDBDatabase"),
        interface::<crate::indexed_db::idb_index::IDBIndex>("IDBIndex"),
        interface::<crate::indexed_db::idb_key_range::IDBKeyRange>("IDBKeyRange"),
        interface::<crate::indexed_db::idb_object_store::IDBObjectStore>("IDBObjectStore"),
        interface::<crate::indexed_db::idb_open_db_request::IDBOpenDBRequest>("IDBOpenDBRequest"),
        interface::<crate::indexed_db::idb_record::IDBRecord>("IDBRecord"),
        interface::<crate::indexed_db::idb_request::IDBRequest>("IDBRequest"),
        interface::<crate::indexed_db::idb_transaction::IDBTransaction>("IDBTransaction"),
        internal::<crate::indexed_db::internal::database::Database>("IndexedDB database"),
        internal::<crate::indexed_db::internal::index::Index>("IndexedDB index"),
        internal::<crate::indexed_db::internal::object_store::ObjectStore>("IndexedDB object store"),
    ],
    window_parts: &[WindowPart {
        name: "storage areas",
        wire: Vec::<SavedStorage>::wire,
        write: |writer, _| {
            let window = window_from_global_object(writer.realm().global_object()).expect("the page has a window");
            saved_storages(&window).write(writer);
        },
        read: |loader, wire| {
            let areas = Vec::<SavedStorage>::read(loader, wire)?;
            after_insertion(loader, Stage::Elements, move |loader| {
                let window = window_from_global_object(loader.realm().global_object()).expect("the page has a window");
                areas
                    .into_iter()
                    .try_for_each(|area| restore_storage(loader, &window, area))
            });
            Ok(())
        },
    }],
    kept_by_standards: &[
        // https://w3c.github.io/IndexedDB/#database-interface has the rules for when a connection must not be collected.
        all_of::<crate::indexed_db::idb_database::IDBDatabase>(),
    ],
    made_again: &[
        // The steps that read the body of a response for a cache keep the request until they are collected.
        "ServiceWorkerPendingRequest",
    ],
    what_would_be_lost: &[
        ("IndexedDBStorage", |cell| {
            // SAFETY: The name is that of the class of the cell.
            let storage: StorageRef = unsafe { cell.cast_unchecked() };
            storage.remote().what_is_under_way().map(str::to_string)
        }),
        ("ServiceWorkerPendingRequest", |cell| {
            // SAFETY: As above.
            let request: PendingRequestRef = unsafe { cell.cast_unchecked() };
            is_under_way(request).then(|| "a request about service workers that is under way".to_string())
        }),
    ],
    ..NOTHING
};

/// The DOMException of a request or a transaction.
#[derive(Snapshot, Trace)]
pub(crate) enum SavedException {
    #[snapshot("DOMException")]
    DOMException(Ref<DOMException>),
    #[snapshot("QuotaExceededError")]
    QuotaExceededError(Ref<QuotaExceededError>),
    #[snapshot("RTCError")]
    RTCError(Ref<RTCError>),
}

impl From<AnyDOMException> for SavedException {
    fn from(exception: AnyDOMException) -> Self {
        match exception {
            AnyDOMException::DOMException(exception) => Self::DOMException(exception),
            AnyDOMException::QuotaExceededError(exception) => Self::QuotaExceededError(exception),
            AnyDOMException::RTCError(exception) => Self::RTCError(exception),
        }
    }
}

impl From<SavedException> for AnyDOMException {
    fn from(exception: SavedException) -> Self {
        match exception {
            SavedException::DOMException(exception) => Self::DOMException(exception),
            SavedException::QuotaExceededError(exception) => Self::QuotaExceededError(exception),
            SavedException::RTCError(exception) => Self::RTCError(exception),
        }
    }
}

struct SavedBytes(Vec<u8>);

impl SnapshotField for SavedBytes {
    fn wire() -> Wire {
        Wire::Bytes
    }

    fn write(&self, writer: &mut Writer<'_>) {
        writer.write_bytes(&self.0);
    }

    fn read(loader: &mut Loader<'_>, _: &Wire) -> Result<Self, Refusal> {
        Ok(Self(loader.read_bytes()?.to_vec()))
    }
}

/// A key without the keys in it.
#[derive(Snapshot)]
enum KeyPart {
    #[snapshot("number")]
    Number(f64),
    #[snapshot("date")]
    Date(f64),
    #[snapshot("string")]
    String(Utf16String),
    #[snapshot("binary")]
    Binary(SavedBytes),
    /// The keys follow, as many as this says.
    #[snapshot("array")]
    Array(u64),
}

/// https://w3c.github.io/IndexedDB/#key-construct
pub(crate) struct SavedKey(pub(crate) Rc<Key>);

/// As deep as the browser takes a key from its own files.
const MAX_KEY_DEPTH: usize = 1024;

fn append_parts_of_key(key: &Key, parts: &mut Vec<KeyPart>) {
    parts.push(match key.r#type() {
        KeyType::Number => KeyPart::Number(key.value_as_double()),
        KeyType::Date => KeyPart::Date(key.value_as_double()),
        KeyType::String => KeyPart::String(key.value_as_string().clone()),
        KeyType::Binary => KeyPart::Binary(SavedBytes(key.value_as_byte_buffer().to_vec())),
        KeyType::Array => KeyPart::Array(key.subkeys().len() as u64),
        KeyType::Invalid => unreachable!("no object keeps an invalid key"),
    });
    if key.r#type() == KeyType::Array {
        key.subkeys().iter().for_each(|key| append_parts_of_key(key, parts));
    }
}

fn key_from_parts(parts: &mut impl Iterator<Item = KeyPart>, depth: usize) -> Option<Rc<Key>> {
    Some(match parts.next()? {
        KeyPart::Number(value) if !value.is_nan() => Key::create_number(value),
        KeyPart::Date(value) if !value.is_nan() => Key::create_date(value),
        KeyPart::Number(_) | KeyPart::Date(_) => return None,
        KeyPart::String(value) => Key::create_string(value),
        KeyPart::Binary(value) => Key::create_binary(value.0),
        KeyPart::Array(_) if depth == MAX_KEY_DEPTH => return None,
        KeyPart::Array(count) => Key::create_array(
            (0..count)
                .map(|_| key_from_parts(parts, depth + 1))
                .collect::<Option<_>>()?,
        ),
    })
}

impl SnapshotField for SavedKey {
    fn wire() -> Wire {
        Vec::<KeyPart>::wire()
    }

    fn write(&self, writer: &mut Writer<'_>) {
        let mut parts = Vec::new();
        append_parts_of_key(&self.0, &mut parts);
        parts.write(writer);
    }

    fn read(loader: &mut Loader<'_>, wire: &Wire) -> Result<Self, Refusal> {
        let mut parts = Vec::<KeyPart>::read(loader, wire)?.into_iter();
        match (key_from_parts(&mut parts, 0), parts.next()) {
            (Some(key), None) => Ok(Self(key)),
            _ => Err(Refusal::damaged("a key of IndexedDB is none")),
        }
    }
}
