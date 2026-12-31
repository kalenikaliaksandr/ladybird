/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

#pragma once

#include <AK/Function.h>
#include <AK/Optional.h>
#include <AK/RefCounted.h>
#include <AK/Span.h>
#include <AK/Time.h>
#include <LibGC/HoldsNoCellEdges.h>
#include <LibGC/Ptr.h>
#include <LibIPC/File.h>
#include <LibWeb/Export.h>
#include <LibWeb/Forward.h>
#include <LibWeb/HTML/DedicatedWorkerThreadLink.h>
#include <LibWebCommon/Page/SavedPage.h>

namespace Web {

// Writes the page of the document to the file, once it has nothing to do, for another process to go on with. The page
// hears freeze before and, unless it stays frozen, resume afterwards. Once the time is up, the page is written or
// refused as it is. A process saves one page at a time.
WEB_API void save_page(DOM::Document&, IPC::File, SavedPageKey const&, SavedPageBuild, AfterSavingPage, AK::Duration limit, Function<void(PageSavingResult, ReadonlySpan<RestrictedFrame>)> on_done);

bool is_saving_a_page();

// Whether no page of this process has anything to run.
bool event_loop_is_quiet();

// Ends the freeze of a page that was saved to be closed, or gives up on saving it. The page needs all the ports that it
// handed over when it was saved, and stays frozen if they are not there: they were on their way then, and come next.
WEB_API void let_saved_page_go_on(Page&, Vector<OutsidePort>);

// Ends the workers of a page that was saved to be closed, before anything of it goes on.
WEB_API void close_saved_page(Page&);

// What a user can have left in the documents that the page has in this process and that loading them again would not give
// back: text, scroll positions and selections. Script can have done the same, which nobody can tell. Empty if there is
// nothing.
WEB_API String traces_of_user(Page&);

// The status and the headers of the response that the document was loaded from, one to a line. A line without a name says
// that a service worker controls the document.
WEB_API String response_of_document_for_snapshots(DOM::Document&);

// How many cells of each kind the file has, and which kinds of this build it has none of.
WEB_API String kinds_of_saved_page(IPC::File, SavedPageKey const&);

// Writes a shared worker whose owners are all away, on the worker's thread. One that is saved stands still until one of the
// other two is called.
WEB_API WorkerSavingResult save_shared_worker(HTML::WorkerGlobalScope&, IPC::File, SavedPageKey const&, SavedPageBuild const&);
WEB_API void let_saved_shared_worker_go_on(Vector<OutsidePort>);
WEB_API void end_saved_shared_worker();
// For the thread of a shared worker that goes on from its file.
WEB_API HTML::PageSnapshotMeeting meeting_with_saved_shared_worker(SavedWorkerToLoad);
bool give_ports_to_saved_shared_worker(void* meeting, Vector<OutsidePort>);

// Loads the saved page into the document, which has loaded nothing. It then hears what changed about the tab. A page
// that can't be loaded ends the process.
void load_saved_page(DOM::Document&, SavedPageToLoad);
WEB_API bool is_waiting_for_saved_page(DOM::Document const&);

// The number that the window of the document has in the file, while a frame is made that gets its rights from the browser
// process again.
Optional<u32> window_number_in_saved_page(DOM::Document const&);

// What a navigation holds until it has the document to load the page into.
struct SavedPageHolder final : public RefCounted<SavedPageHolder> {
    explicit SavedPageHolder(SavedPageToLoad page)
        : page(move(page))
    {
    }

    SavedPageToLoad page;
};

}

GC_UNTRACED_CAPTURE(Web::SavedPageHolder);
