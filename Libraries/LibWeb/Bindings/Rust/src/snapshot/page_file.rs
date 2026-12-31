/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! The way of a page to its file and back, for the C++ side, which chooses the moment. The browser process opens the
//! file, makes its key and says which build this is.

use std::fs::File;

use ak::Utf16FlyString;

use super::*;
use crate::bindings::global_object::CppWindow;
use crate::html::broadcast_channel::open_channels_of_agent;
use crate::html::window_or_worker_global_scope::global_scope_objects_if_any;

/// Takes a part of a report, which is lent for the call.
type AppendToReport = unsafe extern "C" fn(context: *mut c_void, text: *const u8, length: usize);

#[repr(u8)]
pub enum WriteOutcome {
    /// The page should have another try, because it has something to do.
    Busy,
    /// The page still had something to do at the last try.
    RefusedForNow,
    Refused,
    Written,
}

#[repr(u8)]
pub enum LoadOutcome {
    /// The document's own load, of nothing, is not over yet.
    TooEarly,
    Refused,
    Loaded,
}

/// NB: Laid out as PageFileABI in Page/PageSnapshot.cpp.
#[repr(C)]
pub struct PageFileAbi {
    /// A file descriptor, or a HANDLE, that the callee takes over.
    file: isize,
    key: *const [u8; 32],
    release: *const u8,
    release_length: usize,
    commit: *const u8,
    commit_length: usize,
    committed_at: u64,
}

fn report_to(context: *mut c_void, append: AppendToReport, report: &str) {
    // SAFETY: The caller gave both for this, and the text is lent for the call.
    unsafe { append(context, report.as_ptr(), report.len()) };
}

/// # Safety
///
/// The caller owns the file, and gives it away.
unsafe fn take_file(file: isize) -> File {
    #[cfg(unix)]
    {
        // SAFETY: Guaranteed by the caller.
        unsafe { std::os::fd::FromRawFd::from_raw_fd(file as i32) }
    }
    #[cfg(windows)]
    {
        // SAFETY: Guaranteed by the caller.
        unsafe { std::os::windows::io::FromRawHandle::from_raw_handle(file as *mut c_void) }
    }
}

/// # Safety
///
/// The bytes must be lent for the call.
unsafe fn to_name(text: *const u8, length: usize) -> String {
    // SAFETY: Guaranteed by the caller.
    String::from_utf8_lossy(unsafe { ak::slice_from_raw_parts(text, length) }).into_owned()
}

/// Writes the page of the document to memory, as `body`, which web_page_snapshot_write_file() takes. The report says what
/// became of it.
///
/// # Safety
///
/// `append` must be a function that takes `context`, and `add_restricted_frame` one that takes `frames`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn web_page_snapshot_write(
    document: &LentCppCell<cpp_class::Document>,
    is_last_try: bool,
    body: &mut *mut Vec<u8>,
    context: *mut c_void,
    append: AppendToReport,
    frames: *mut c_void,
    add_restricted_frame: unsafe extern "C" fn(
        frames: *mut c_void,
        window_number: u32,
        navigable: &CrossProcessId,
        document: &CrossProcessId,
    ),
) -> WriteOutcome {
    let vm = document.vm();
    let document = CppDocument::from_lent(document);
    let start = std::time::Instant::now();
    LOSSES.take();
    leftovers::forget_the_refused_cells();
    let result = write_page(vm, &document);
    let elapsed = start.elapsed().as_secs_f64() * 1000.0;
    let (outcome, report) = match result {
        Err(refusals) if !is_last_try && refusals.iter().all(is_busy) => return WriteOutcome::Busy,
        Err(refusals) => (
            if refusals.iter().all(is_busy) {
                WriteOutcome::RefusedForNow
            } else {
                WriteOutcome::Refused
            },
            format!(
                "refused in {elapsed:.1} ms\n{}{}",
                list_of(&refusals),
                leftovers::describe_what_holds_the_refused_cells()
            ),
        ),
        Ok(_) if response_of(&document).is_none() => (
            WriteOutcome::Refused,
            "refused\nthe response of the document is not known\n".to_string(),
        ),
        Ok(WrittenPage {
            bytes,
            restricted_frames,
        }) => {
            for frame in restricted_frames {
                // SAFETY: Guaranteed by the caller.
                unsafe { add_restricted_frame(frames, frame.window_number, &frame.navigable, &frame.document) };
            }
            let losses = LOSSES.take().into_iter();
            let losses: String = losses.map(|(what, count)| format!("lost: {what} ×{count}\n")).collect();
            let report = format!("saved {} bytes in {elapsed:.1} ms\n{losses}", bytes.len());
            *body = Box::into_raw(Box::new(bytes));
            (WriteOutcome::Written, report)
        }
    };
    let list = leftovers::LIST.take();
    let is_written = matches!(outcome, WriteOutcome::Written);
    let held = (is_written && !list.is_empty()).then(leftovers::describe_what_holds_the_refused_cells);
    report_to(context, append, &(report + &list + &held.unwrap_or_default()));
    outcome
}

/// Writes what web_page_snapshot_write() made to the file, compressed and sealed. Any thread may do this. The report says
/// what went wrong. The file may be a pipe to the browser process, which sees to it that the data gets to the disk.
///
/// # Safety
///
/// `body` must come from web_page_snapshot_write() and is gone afterwards. `page_file` must be as it says.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn web_page_snapshot_write_file(
    body: *mut Vec<u8>,
    page_file: &PageFileAbi,
    context: *mut c_void,
    append: AppendToReport,
) -> bool {
    // SAFETY: Guaranteed by the caller.
    let (body, mut file, key, release, commit) = unsafe {
        (
            Box::from_raw(body),
            take_file(page_file.file),
            &*page_file.key,
            to_name(page_file.release, page_file.release_length),
            to_name(page_file.commit, page_file.commit_length),
        )
    };
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH);
    let header = container::Header {
        release,
        commit,
        committed_at: page_file.committed_at,
        saved_at: now.map_or(0, |now| now.as_secs()),
        unpacked_size: body.len() as u64,
    };
    match container::write(&mut file, key, &header, |output| output.push(&body)) {
        Ok(()) => true,
        // NB: The browser process closes its end of the pipe at the limit for the size of a file.
        Err(container::Error::Io(std::io::ErrorKind::BrokenPipe)) => {
            report_to(context, append, "not written: TooLarge\n");
            false
        }
        Err(error) => {
            report_to(context, append, &format!("not written: {error:?}\n"));
            false
        }
    }
}

/// Lets go of what web_page_snapshot_write() made, for a page that is not to be written after all.
///
/// # Safety
///
/// `body` must come from web_page_snapshot_write() and is gone afterwards.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn web_page_snapshot_free_body(body: *mut Vec<u8>) {
    // SAFETY: Guaranteed by the caller.
    drop(unsafe { Box::from_raw(body) });
}

/// Passes on the status and the headers of the response that the document was loaded from, one to a line.
///
/// # Safety
///
/// `append` must be a function that takes `context`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn web_page_snapshot_response(
    document: &LentCppCell<cpp_class::Document>,
    context: *mut c_void,
    append: AppendToReport,
) {
    report_to(
        context,
        append,
        &response_to_load_with(&CppDocument::from_lent(document)),
    );
}

/// What a window has event listeners for that only other pages, or the browser process, bring about.
#[repr(C)]
pub struct WindowListenersAbi {
    storage_events: bool,
    cookie_changes: bool,
}

#[unsafe(no_mangle)]
pub extern "C" fn web_page_snapshot_listeners_of_window(window: &LentCppCell<cpp_class::Window>) -> WindowListenersAbi {
    let vm = window.vm();
    let window = CppWindow::from_lent(window);
    let storage = Utf16FlyString::from_utf8("storage");
    let cookie_store = global_scope_objects_if_any(vm, window.realm()).and_then(|objects| objects.cookie_store.get());
    WindowListenersAbi {
        storage_events: dom_bindings::has_event_listener(on_main_thread(vm), window.event_target_cell(), &storage),
        cookie_changes: cookie_store.is_some_and(|cookie_store| cookie_store.listens_to_changes()),
    }
}

/// Passes on the storage key and the name of each open BroadcastChannel of this thread's agent, whose strings are lent.
///
/// # Safety
///
/// `append` must be a function that takes `context`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn web_page_snapshot_open_broadcast_channels(
    context: *mut c_void,
    append: unsafe extern "C" fn(context: *mut c_void, storage_key: ak::Span<'_, u8>, name: usize),
) {
    for (storage_key, name) in open_channels_of_agent() {
        let storage_key = storage_key.origin.serialize();
        // SAFETY: Guaranteed by the caller.
        unsafe { append(context, ak::Span::new(storage_key.as_bytes()), name.raw_identity()) };
    }
}

fn read_file(file: &mut File, key: &[u8; 32]) -> Result<Vec<u8>, Refusal> {
    let mut body = Vec::new();
    let read = container::read(file, key, |chunk| {
        body.extend_from_slice(chunk);
        Ok(())
    });
    read.map(|_| body)
        .map_err(|error| Refusal::new(format!("the file cannot be read: {error:?}")))
}

/// Lists the kinds of cells in a file, for the set of stored pages, which has to have something of every kind.
///
/// # Safety
///
/// `file` must be a file that the caller owns, which is gone afterwards. `append` must be a function that takes `context`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn web_page_snapshot_list_kinds(
    file: isize,
    key: &[u8; 32],
    context: *mut c_void,
    append: AppendToReport,
) {
    // SAFETY: Guaranteed by the caller.
    let mut file = unsafe { take_file(file) };
    let kinds = read_file(&mut file, key).and_then(|body| snapshot::describe(&body));
    report_to(context, append, &kinds.unwrap_or_else(|refusal| format!("{refusal}\n")));
}

/// Loads the page of the file into the document, which has loaded nothing. If this refuses, the process has to end: some
/// cells may have no state.
///
/// # Safety
///
/// `file` must be a file that the caller owns, which is gone afterwards unless this is too early. `append` must be a
/// function that takes `context`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn web_page_snapshot_load(
    document: &LentCppCell<cpp_class::Document>,
    file: isize,
    key: &[u8; 32],
    context: *mut c_void,
    append: AppendToReport,
) -> LoadOutcome {
    let vm = document.vm();
    let document = CppDocument::from_lent(document);
    if !dom_bindings::document_is_completely_loaded(on_main_thread(vm), document.cell()) {
        return LoadOutcome::TooEarly;
    }
    let start = std::time::Instant::now();
    // SAFETY: Guaranteed by the caller.
    let mut file = unsafe { take_file(file) };
    let result = read_file(&mut file, key)
        .map_err(|error| vec![error])
        .and_then(|body| load_page(vm, &document, &body));
    let elapsed = start.elapsed().as_secs_f64() * 1000.0;
    match result {
        Ok(()) => {
            let start = std::time::Instant::now();
            if std::env::var_os("LADYBIRD_MEASURE_PAGE").is_some() {
                // SAFETY: The document is live.
                unsafe { web_page_snapshot_update_layout(document.as_ptr()) };
            }
            let first_layout = start.elapsed().as_secs_f64() * 1000.0;
            let report = format!("loaded in {elapsed:.1} ms, first style and layout {first_layout:.1} ms\n");
            report_to(context, append, &report);
            LoadOutcome::Loaded
        }
        Err(refusals) => {
            report_to(context, append, &format!("not loaded: {}", list_of(&refusals)));
            LoadOutcome::Refused
        }
    }
}
