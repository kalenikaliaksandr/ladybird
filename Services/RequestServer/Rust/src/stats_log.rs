/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! A log of statistics about the process: one line of JSON per sample, and the snapshots that a measurement asks for.

use std::ffi::c_void;
use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::Path;
use std::sync::Mutex;
use std::time::Duration;

use serde_json::{Map, Value, json};

/// The clock that every process of the browser stamps its samples with.
#[cfg(unix)]
fn monotonic_time_in_nanoseconds() -> i64 {
    let mut now = libc::timespec { tv_sec: 0, tv_nsec: 0 };
    // SAFETY: This writes the time to `now`.
    unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &raw mut now) };
    now.tv_sec * 1_000_000_000 + now.tv_nsec
}

/// The clock that every process of the browser stamps its samples with.
#[cfg(windows)]
fn monotonic_time_in_nanoseconds() -> i64 {
    use windows_sys::Win32::System::Performance::{QueryPerformanceCounter, QueryPerformanceFrequency};

    let (mut ticks_per_second, mut ticks) = (0, 0);
    // SAFETY: Each call writes a number through the pointer it is given.
    unsafe {
        QueryPerformanceFrequency(&raw mut ticks_per_second);
        QueryPerformanceCounter(&raw mut ticks);
    }
    (ticks as f64 / (ticks_per_second as f64 / 1_000_000_000.0)) as i64
}

/// How often the process takes a sample.
pub const SAMPLING_INTERVAL: Duration = Duration::from_millis(100);

/// The file of the directory that a measurement appends snapshot requests to, as Core::StatsLog names it.
const CONTROL_FILE_NAME: &str = "control.ndjson";

/// Allocator statistics, filled in by the C++ entry point, which declares the same structure.
#[repr(C)]
#[derive(Default)]
pub struct AllocatorStats {
    has_mimalloc_stats: bool,
    mimalloc_current_rss_bytes: usize,
    mimalloc_peak_rss_bytes: usize,
    mimalloc_current_commit_bytes: usize,
    mimalloc_peak_commit_bytes: usize,
    has_malloc_stats: bool,
    malloc_arena_bytes: usize,
    malloc_allocated_bytes: usize,
    malloc_free_bytes: usize,
    malloc_mmap_bytes: usize,
}

pub type SampleAllocators = unsafe extern "C" fn(stats: *mut AllocatorStats);

pub type WriteBytes = unsafe extern "C" fn(context: *mut c_void, bytes: *const u8, length: usize);

/// Writes what every process reports in a snapshot as one JSON object through `write`, after giving back memory first
/// if `floor` is true. The C++ entry point declares the same function type.
pub type SnapshotProcessMemory = unsafe extern "C" fn(floor: bool, write: WriteBytes, context: *mut c_void);

/// A request for a snapshot, read from the control file.
pub struct SnapshotRequest {
    request: u64,
    label: String,
    floor: bool,
}

pub struct StatsLog {
    path: String,
    process_name: &'static str,
    file: File,
    control_file: Option<File>,
    unread_requests: Mutex<Vec<u8>>,
    sample_allocators: Option<SampleAllocators>,
    snapshot_process_memory: Option<SnapshotProcessMemory>,
}

/// Opens the control file for reading at its end, creating it if needed, or returns `None` if that fails.
fn open_control_file(path: &str) -> Option<File> {
    let mut creator = OpenOptions::new();
    creator.append(true).create(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        creator.mode(0o600).custom_flags(libc::O_NOFOLLOW);
    }
    if let Err(error) = creator.open(path) {
        ak::warnln!("Could not create stats control file '{path}': {error}");
        return None;
    }
    let mut reader = OpenOptions::new();
    reader.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        reader.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let mut file = match reader.open(path) {
        Ok(file) => file,
        Err(error) => {
            ak::warnln!("Could not open stats control file '{path}': {error}");
            return None;
        }
    };
    // NB: Requests written before this process started are not for it.
    file.seek(SeekFrom::End(0)).ok()?;
    Some(file)
}

unsafe extern "C" fn append_bytes(context: *mut c_void, bytes: *const u8, length: usize) {
    // SAFETY: The context is the vector that snapshot() passes, and the bytes are readable for the call.
    let (output, bytes) = unsafe { (&mut *context.cast::<Vec<u8>>(), ak::slice_from_raw_parts(bytes, length)) };
    output.extend_from_slice(bytes);
}

impl StatsLog {
    /// Opens the log of this process in a directory. An empty directory leaves logging disabled, without opening a
    /// file.
    pub fn create(
        directory: &str,
        process_name: &'static str,
        sample_allocators: Option<SampleAllocators>,
        snapshot_process_memory: Option<SnapshotProcessMemory>,
    ) -> Result<Option<Self>, String> {
        if directory.is_empty() {
            return Ok(None);
        }
        if !Path::new(directory).is_absolute() {
            return Err("--stats-log-dir must be an absolute path".to_owned());
        }
        std::fs::create_dir_all(directory)
            .map_err(|error| format!("Could not create stats log directory '{directory}': {error}"))?;

        // NB: The control file is opened before the log exists, so a process whose log a measurement sees reads every
        //     request that the measurement writes from then on.
        let control_file = open_control_file(&format!("{directory}/{CONTROL_FILE_NAME}"));

        let path = format!("{directory}/{process_name}.{}.jsonl", std::process::id());
        let mut options = OpenOptions::new();
        options.append(true).create(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600).custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
        }
        let file = options
            .open(&path)
            .map_err(|error| format!("Could not open stats log '{path}': {error}"))?;
        let is_regular_file = file.metadata().is_ok_and(|metadata| metadata.is_file());
        if !is_regular_file {
            return Err(format!("Stats log '{path}' is not a regular file"));
        }

        ak::warnln!("Stats log: {path}");
        Ok(Some(Self {
            path,
            process_name,
            file,
            control_file,
            unread_requests: Mutex::new(Vec::new()),
            sample_allocators,
            snapshot_process_memory,
        }))
    }

    /// Writes a sample with the allocator statistics and whatever `collect_values` adds.
    pub fn sample(&self, collect_values: impl FnOnce(&mut Map<String, Value>)) {
        let mut values = Map::new();

        if let Some(sample_allocators) = self.sample_allocators {
            let mut stats = AllocatorStats::default();
            // SAFETY: The entry point gave a function that fills in the structure it is handed.
            unsafe { sample_allocators(&raw mut stats) };
            if stats.has_mimalloc_stats {
                values.insert(
                    "mimalloc.current_rss_bytes".to_owned(),
                    json!(stats.mimalloc_current_rss_bytes),
                );
                values.insert(
                    "mimalloc.peak_rss_bytes".to_owned(),
                    json!(stats.mimalloc_peak_rss_bytes),
                );
                values.insert(
                    "mimalloc.current_commit_bytes".to_owned(),
                    json!(stats.mimalloc_current_commit_bytes),
                );
                values.insert(
                    "mimalloc.peak_commit_bytes".to_owned(),
                    json!(stats.mimalloc_peak_commit_bytes),
                );
            }
            if stats.has_malloc_stats {
                values.insert("malloc.arena_bytes".to_owned(), json!(stats.malloc_arena_bytes));
                values.insert("malloc.allocated_bytes".to_owned(), json!(stats.malloc_allocated_bytes));
                values.insert("malloc.free_bytes".to_owned(), json!(stats.malloc_free_bytes));
                values.insert("malloc.mmap_bytes".to_owned(), json!(stats.malloc_mmap_bytes));
            }
        }

        collect_values(&mut values);

        let mut record = Map::new();
        record.insert("type".to_owned(), json!("sample"));
        record.insert("values".to_owned(), Value::Object(values));
        self.write_record(record);
    }

    /// The snapshot requests that the control file got since the last call.
    pub fn take_snapshot_requests(&self) -> Vec<SnapshotRequest> {
        let Some(mut control_file) = self.control_file.as_ref() else {
            return Vec::new();
        };
        let mut unread = self
            .unread_requests
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut buffer = [0; 4096];
        while let Ok(length @ 1..) = control_file.read(&mut buffer) {
            unread.extend_from_slice(&buffer[..length]);
        }
        let mut requests = Vec::new();
        while let Some(newline) = unread.iter().position(|&byte| byte == b'\n') {
            let line: Vec<u8> = unread.drain(..=newline).collect();
            let Ok(Value::Object(request)) = serde_json::from_slice::<Value>(&line[..newline]) else {
                ak::warnln!("Ignoring a malformed stats snapshot request");
                continue;
            };
            requests.push(SnapshotRequest {
                request: request.get("request").and_then(Value::as_u64).unwrap_or(0),
                label: request.get("label").and_then(Value::as_str).unwrap_or("").to_owned(),
                floor: request.get("floor").and_then(Value::as_bool).unwrap_or(false),
            });
        }
        requests
    }

    /// Answers a snapshot request with what every process reports and whatever `add_data` adds.
    pub fn snapshot(&self, request: &SnapshotRequest, add_data: impl FnOnce(&mut Map<String, Value>)) {
        let started = monotonic_time_in_nanoseconds();
        let mut data = Map::new();
        if let Some(snapshot_process_memory) = self.snapshot_process_memory {
            let mut output = Vec::<u8>::new();
            // SAFETY: The entry point gave a function that writes through `append_bytes` into `output` for the call.
            unsafe { snapshot_process_memory(request.floor, append_bytes, (&raw mut output).cast()) };
            if let Ok(Value::Object(process_memory)) = serde_json::from_slice::<Value>(&output) {
                data.extend(process_memory);
            }
        }
        add_data(&mut data);
        data.insert(
            "duration_ns".to_owned(),
            json!(monotonic_time_in_nanoseconds() - started),
        );

        let mut record = Map::new();
        record.insert("type".to_owned(), json!("snapshot"));
        record.insert("request".to_owned(), json!(request.request));
        record.insert("label".to_owned(), json!(request.label));
        record.insert("floor".to_owned(), json!(request.floor));
        record.insert("data".to_owned(), Value::Object(data));
        self.write_record(record);
    }

    fn write_record(&self, mut record: Map<String, Value>) {
        record.insert("time_ns".to_owned(), json!(monotonic_time_in_nanoseconds()));
        record.insert("process".to_owned(), json!(self.process_name));
        record.insert("pid".to_owned(), json!(std::process::id()));

        let mut line = Value::Object(record).to_string();
        line.push('\n');
        if let Err(error) = (&self.file).write_all(line.as_bytes()) {
            ak::warnln!("Could not write stats log '{}': {error}", self.path);
            // A partial timeline must not be mistaken for a successful measurement.
            std::process::exit(1);
        }
    }
}
