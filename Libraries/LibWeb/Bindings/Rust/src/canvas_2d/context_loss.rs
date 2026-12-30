/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

use super::context::{ContextState, Offscreen, OnScreen, RenderingContext2D};
use super::exports::notify_backing_storage_lost;
use crate::bindings::interface::{Ref, Wrapped};
use core::cell::RefCell;
use libjs_rust::api::{EmbedderCell, GcWeak, MarkedVec, Trace, Vm};

#[derive(Clone, Copy, Trace)]
pub(crate) enum ContextRef {
    OnScreen(Ref<RenderingContext2D<OnScreen>>),
    Offscreen(Ref<RenderingContext2D<Offscreen>>),
}

impl ContextRef {
    pub(super) fn state(&self) -> &ContextState {
        match self {
            Self::OnScreen(context) => context,
            Self::Offscreen(context) => context,
        }
    }
}

#[derive(Clone)]
enum WeakContext {
    OnScreen(GcWeak<EmbedderCell<Wrapped<RenderingContext2D<OnScreen>>>>),
    Offscreen(GcWeak<EmbedderCell<Wrapped<RenderingContext2D<Offscreen>>>>),
}

impl WeakContext {
    fn get(&self) -> Option<ContextRef> {
        match self {
            Self::OnScreen(context) => context.get().map(ContextRef::OnScreen),
            Self::Offscreen(context) => context.get().map(ContextRef::Offscreen),
        }
    }
}

struct ContextsOfThisThread {
    contexts: Vec<WeakContext>,
    live_after_pruning: usize,
    kept_alive_until_told_of_loss: Option<MarkedVec<'static, ContextRef>>,
}

impl ContextsOfThisThread {
    const CONTEXTS_BEFORE_FIRST_PRUNING: usize = 128;

    fn add(&mut self, vm: &Vm, context: ContextRef) {
        if self.contexts.len() >= (2 * self.live_after_pruning).max(Self::CONTEXTS_BEFORE_FIRST_PRUNING) {
            self.contexts.retain(|context| context.get().is_some());
            self.live_after_pruning = self.contexts.len();
        }
        self.contexts.push(match context {
            ContextRef::OnScreen(context) => WeakContext::OnScreen(GcWeak::new(vm.heap(), context)),
            ContextRef::Offscreen(context) => WeakContext::Offscreen(GcWeak::new(vm.heap(), context)),
        });
    }
}

thread_local! {
    static CONTEXTS_OF_THIS_THREAD: RefCell<ContextsOfThisThread> = const {
        RefCell::new(ContextsOfThisThread {
            contexts: Vec::new(),
            live_after_pruning: 0,
            kept_alive_until_told_of_loss: None,
        })
    };
}

pub(crate) fn register_context(vm: &Vm, context: ContextRef) {
    CONTEXTS_OF_THIS_THREAD.with_borrow_mut(|contexts| contexts.add(vm, context));
}

pub(crate) fn forget_contexts_of_agent() {
    CONTEXTS_OF_THIS_THREAD.with_borrow_mut(|contexts| {
        contexts.contexts.clear();
        contexts.live_after_pruning = 0;
        contexts.kept_alive_until_told_of_loss = None;
    });
}

pub(super) fn live_contexts_of_this_thread(vm: &Vm) -> MarkedVec<'_, ContextRef> {
    let live_contexts = MarkedVec::new(vm);
    CONTEXTS_OF_THIS_THREAD.with_borrow(|contexts| {
        for context in contexts.contexts.iter().filter_map(WeakContext::get) {
            live_contexts.push(context);
        }
    });
    live_contexts
}

fn for_each_context(mut visit: impl FnMut(ContextRef)) {
    let contexts = live_contexts_of_this_thread(Vm::of_this_thread());
    for index in 0..contexts.len() {
        if let Some(context) = contexts.get(index) {
            visit(context);
        }
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn web_canvas_2d_take_pictures_of_this_thread() {
    crate::html::html_canvas_element::take_placeholder_pictures();
    for_each_context(|context| context.state().take_picture());
}

#[unsafe(no_mangle)]
pub extern "C" fn web_canvas_2d_lose_contents_of_this_thread() {
    crate::html::html_canvas_element::lose_placeholders();
    // NB: The task that tells the page of the loss would keep its context alive, but is only queued once there is a
    //     Compositor to restore the context in.
    let contexts_to_tell_of_loss = MarkedVec::new(Vm::of_this_thread());
    for_each_context(|context| {
        context.state().lose_content();
        if context.state().needs_loss_event() {
            contexts_to_tell_of_loss.push(context);
        }
    });
    CONTEXTS_OF_THIS_THREAD.with_borrow_mut(|contexts| {
        contexts.kept_alive_until_told_of_loss = Some(contexts_to_tell_of_loss);
    });
}

#[unsafe(no_mangle)]
pub extern "C" fn web_canvas_2d_announce_lost_contents_of_this_thread() {
    crate::html::html_canvas_element::restore_placeholders();
    for_each_context(notify_backing_storage_lost);
    CONTEXTS_OF_THIS_THREAD.with_borrow_mut(|contexts| contexts.kept_alive_until_told_of_loss = None);
}
