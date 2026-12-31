/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! The way of a page to its file and back, for the C++ side, which chooses the moment. The browser process opens the
//! file, makes its key and says which build this is.

use std::collections::HashMap;
use std::fs::File;

use ak::{Utf16FlyString, Utf16String};
use libipc_rust::{Decoder, Encoder, TransportHandle};

use super::*;
use crate::bindings::global_object::CppWindow;
use crate::html::broadcast_channel::open_channels_of_agent;
use crate::html::port_channel::PortLink;
use crate::html::structured_serialize::transfer_data_holder::{from_cpp_holder, into_cpp_holder};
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

/// An OutsidePort of LibWebCommon, whose holders the callee takes over.
///
/// NB: Laid out as OutsidePortABI in Page/PageSnapshot.cpp.
#[repr(C)]
pub struct OutsidePortAbi {
    number: u64,
    /// The number of the link to the other end, or 0 if that one is gone.
    link: u64,
    /// Data holders, one for each message.
    messages: *const *mut c_void,
    message_count: usize,
    /// A data holder with the encoded transport handle, or null.
    transport: *mut c_void,
}

type TakeOutsidePort = unsafe extern "C" fn(context: *mut c_void, &OutsidePortAbi);

/// # Safety
///
/// The caller must hand over all holders of the ports.
unsafe fn take_outside_ports(ports: *const OutsidePortAbi, count: usize) -> HashMap<u64, HandedOverPort> {
    // SAFETY: Guaranteed by the caller.
    let ports = unsafe { ak::slice_from_raw_parts(ports, count) };
    let ports = ports.iter().map(|port| {
        // SAFETY: Guaranteed by the caller.
        let (messages, transport) = unsafe {
            let messages = ak::slice_from_raw_parts(port.messages, port.message_count);
            (
                messages.iter().map(|holder| from_cpp_holder(*holder)).collect(),
                (!port.transport.is_null()).then(|| from_cpp_holder(port.transport)),
            )
        };
        // NB: The other end is as good as gone if there is no way to it.
        let transport = transport
            .and_then(|(bytes, attachments)| Decoder::new(&bytes, attachments).decode::<TransportHandle>().ok())
            .map(|handle| PortLink { handle, id: port.link });
        (port.number, HandedOverPort { messages, transport })
    });
    ports.collect()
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
/// became of it. A page that is written and stays frozen needs web_page_snapshot_let_page_go_on() to go on, or
/// web_page_snapshot_end_page().
///
/// # Safety
///
/// `append` must be a function that takes `context`, and `add_restricted_frame` one that takes `frames`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn web_page_snapshot_write(
    document: &LentCppCell<cpp_class::Document>,
    is_last_try: bool,
    stays_frozen: bool,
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
    let result = write_page(vm, &document, stays_frozen);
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
        Ok(_) if response_of(&document).is_none() => {
            workers::let_page_go_on(vm, HashMap::new());
            (
                WriteOutcome::Refused,
                "refused\nthe response of the document is not known\n".to_string(),
            )
        }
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

/// Does what web_page_snapshot_write() does with a page for a shared worker, on the worker's thread. The worker stands still
/// if it is written. `on_worker` gets its URL, the status of its response and its time origin, and `on_header` each header
/// of its response.
///
/// # Safety
///
/// `global_scope` must be a live WorkerGlobalScope of this thread, and the functions must take `context`. Nothing further up
/// the stack may hold a cell that is not rooted.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn web_page_snapshot_write_shared_worker(
    global_scope: *mut c_void,
    body: &mut *mut Vec<u8>,
    context: *mut c_void,
    on_worker: unsafe extern "C" fn(*mut c_void, ak::Span<'_, u8>, u16, f64),
    on_header: unsafe extern "C" fn(*mut c_void, ak::Span<'_, u8>, ak::Span<'_, u8>),
    append: AppendToReport,
) -> bool {
    // SAFETY: Guaranteed by the caller.
    let global_scope = unsafe { crate::html::worker_global_scope::WorkerGlobalScope::of(global_scope) };
    match workers::write_shared_worker(Vm::of_this_thread(), global_scope) {
        Ok(worker) => {
            // SAFETY: Guaranteed by the caller.
            unsafe {
                on_worker(context, ak::Span::new(&worker.url), worker.status, worker.time_origin);
                for (name, value) in &worker.headers {
                    on_header(context, ak::Span::new(name), ak::Span::new(value));
                }
            }
            *body = Box::into_raw(Box::new(worker.body));
            true
        }
        Err(refusals) => {
            report_to(context, append, &refusals);
            false
        }
    }
}

/// A SavedWorkerToLoad of LibWebCommon.
///
/// NB: Laid out as SavedWorkerABI in Page/PageSnapshot.cpp.
#[repr(C)]
pub struct SavedWorkerAbi<'a> {
    /// As in PageFileAbi.
    file: isize,
    key: *const [u8; 32],
    url: ak::Span<'a, u8>,
    status: u16,
    time_origin: f64,
    headers: *const [ak::Span<'a, u8>; 2],
    header_count: usize,
    numbers_of_outside_ports: *const u64,
    outside_port_count: usize,
}

/// Reads the file of a shared worker, and returns the share of the meeting that its thread takes.
///
/// # Safety
///
/// `worker` must be as it says, and hand over its file.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn web_page_snapshot_meeting_with_shared_worker(worker: &SavedWorkerAbi<'_>) -> *const c_void {
    // SAFETY: Guaranteed by the caller.
    let (mut file, key, headers, numbers_of_outside_ports) = unsafe {
        (
            take_file(worker.file),
            &*worker.key,
            ak::slice_from_raw_parts(worker.headers, worker.header_count),
            ak::slice_from_raw_parts(worker.numbers_of_outside_ports, worker.outside_port_count),
        )
    };
    // NB: The worker refuses an empty file, and says so to the page that waits for it and to the browser process.
    let body = read_file(&mut file, key).unwrap_or_else(|error| {
        ak::warnln!("A shared worker is not loaded: {error}");
        Vec::new()
    });
    let headers = headers.iter();
    let file = workers::SharedWorkerFile {
        url: worker.url.as_slice().to_vec(),
        status: worker.status,
        headers: headers
            .map(|[name, value]| (name.as_slice().to_vec(), value.as_slice().to_vec()))
            .collect(),
        time_origin: worker.time_origin,
        body,
    };
    workers::meeting_with_shared_worker(file, numbers_of_outside_ports)
}

/// Gives a shared worker that web_page_snapshot_load_worker() loads its ports. Returns false if it can't go on with them.
///
/// # Safety
///
/// `meeting` must be a share of a live meeting, and the caller must hand over all holders of the ports.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn web_page_snapshot_give_ports_to_worker(
    meeting: *const c_void,
    ports: *const OutsidePortAbi,
    count: usize,
) -> bool {
    // SAFETY: Guaranteed by the caller.
    unsafe { workers::give_outside_ports(meeting, take_outside_ports(ports, count)) }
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

/// Gives C++ the ports of the page that web_page_snapshot_write() left frozen whose other ends are not in the file, with
/// what waits for them and is not in the file either.
///
/// # Safety
///
/// `take` must be a function that takes `context`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn web_page_snapshot_hand_ports_over(context: *mut c_void, take: TakeOutsidePort) {
    for (number, port) in workers::hand_ports_of_page_over(Vm::of_this_thread()) {
        let messages: Vec<_> = port
            .messages
            .into_iter()
            .map(|(bytes, attachments)| into_cpp_holder(&bytes, attachments))
            .collect();
        let link = port.transport.as_ref().map_or(0, |link| link.id);
        let transport = port.transport.map_or(core::ptr::null_mut(), |link| {
            let mut encoder = Encoder::new();
            encoder
                .encode_owned(link.handle)
                .expect("the handle of a transport can be sent on");
            let (bytes, attachments) = encoder.finish();
            into_cpp_holder(&bytes, attachments)
        });
        let port = OutsidePortAbi {
            number,
            link,
            messages: messages.as_ptr(),
            message_count: messages.len(),
            transport,
        };
        // SAFETY: Guaranteed by the caller.
        unsafe { take(context, &port) };
    }
}

/// Has the workers of the page that web_page_snapshot_write() left frozen go on, and gives the page its ports back. Returns
/// false if some of them are missing, and the page has to stay frozen.
///
/// # Safety
///
/// The caller must hand over all holders of the ports.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn web_page_snapshot_let_page_go_on(ports: *const OutsidePortAbi, count: usize) -> bool {
    // SAFETY: Guaranteed by the caller.
    let ports = unsafe { take_outside_ports(ports, count) };
    workers::let_page_go_on(Vm::of_this_thread(), ports)
}

/// Has the workers of the page that web_page_snapshot_write() left frozen end with it.
#[unsafe(no_mangle)]
pub extern "C" fn web_page_snapshot_end_page() {
    workers::end_page();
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

/// Lists those of the workers of this agent, and of theirs, as they were when it was last written.
///
/// # Safety
///
/// `append` must be a function that takes `context`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn web_page_snapshot_open_broadcast_channels_of_workers(
    context: *mut c_void,
    append: unsafe extern "C" fn(context: *mut c_void, storage_key: ak::Span<'_, u8>, name: usize),
) {
    for (storage_key, name) in workers::broadcast_channels_of_workers() {
        let name = Utf16String::from_utf16(&name);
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
/// `file` must be a file that the caller owns, which is gone afterwards unless this is too early, and so are the holders
/// of the ports. `append` and `on_loaded` must be functions that take `context`. The latter is called before anything of
/// the page or its workers runs, and has to end the process if nothing may.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn web_page_snapshot_load(
    document: &LentCppCell<cpp_class::Document>,
    file: isize,
    key: &[u8; 32],
    ports: *const OutsidePortAbi,
    port_count: usize,
    goes_on_without_what_is_gone: bool,
    context: *mut c_void,
    append: AppendToReport,
    on_loaded: unsafe extern "C" fn(context: *mut c_void),
) -> LoadOutcome {
    let vm = document.vm();
    let document = CppDocument::from_lent(document);
    if !dom_bindings::document_is_completely_loaded(on_main_thread(vm), document.cell()) {
        return LoadOutcome::TooEarly;
    }
    let start = std::time::Instant::now();
    let on_loaded = || {
        let elapsed = start.elapsed().as_secs_f64() * 1000.0;
        let start = std::time::Instant::now();
        if std::env::var_os("LADYBIRD_MEASURE_PAGE").is_some() {
            // SAFETY: The document is live.
            unsafe { web_page_snapshot_update_layout(document.as_ptr()) };
        }
        let first_layout = start.elapsed().as_secs_f64() * 1000.0;
        let report = format!("loaded in {elapsed:.1} ms, first style and layout {first_layout:.1} ms\n");
        report_to(context, append, &report);
        // SAFETY: Guaranteed by the caller.
        unsafe { on_loaded(context) };
    };
    // SAFETY: Guaranteed by the caller.
    let (mut file, ends_that_lead_out) = unsafe { (take_file(file), take_outside_ports(ports, port_count)) };
    let result = read_file(&mut file, key).map_err(|error| vec![error]).and_then(|body| {
        let outside = workers::OutsideOfPage {
            ends_that_lead_out,
            goes_on_without_what_is_gone,
        };
        load_page(vm, &document, &body, outside, on_loaded)
    });
    if let Err(refusals) = result {
        report_to(context, append, &format!("not loaded: {}", list_of(&refusals)));
        return LoadOutcome::Refused;
    }
    LoadOutcome::Loaded
}
