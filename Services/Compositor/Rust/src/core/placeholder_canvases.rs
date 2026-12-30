/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! The placeholder canvases of WebContent processes, each of which shows the frames that an OffscreenCanvas commits to
//! it, from whichever process the OffscreenCanvas is in.

use super::CompositorCore;
use crate::host::WebContentClientId;
use crate::raster_host::SharedMemory;
use crate::surfaces::painting_surface::PaintingSurface;
use crate::surfaces::presentable_surface::PresentableSurfacePool;
use crate::webgl::host::MappedMemory;
use ak::time::MonotonicTime;
use libcompositing_rust::display_list::commands::CanvasId;
use libcompositing_rust::ipc_types::compositor_web_content_client::messages::PlaceholderCanvasCommitted;
use libcompositing_rust::ipc_types::{
    Compositing_PlaceholderCanvasToken as Token, Gfx_AlphaType, Web_Bindings_PredefinedColorSpace,
};
use libcompositing_rust::scrolling::CompositorContextId;
use libgfx_rust::{IntRect, IntSize};
use std::collections::HashMap;
use std::rc::Rc;

struct PlaceholderCanvas {
    owner: WebContentClientId,
    token: Token,
    generation: u64,
    presented_surfaces: PresentableSurfacePool,
    size: IntSize,
    is_origin_clean: bool,
}

#[derive(Default)]
pub struct PlaceholderCanvases {
    canvases: HashMap<CanvasId, PlaceholderCanvas>,
    ids: HashMap<Token, CanvasId>,
}

impl PlaceholderCanvases {
    fn for_commit(&mut self, token: Token) -> Option<(CanvasId, &mut PlaceholderCanvas)> {
        let id = *self.ids.get(&token)?;
        Some((id, self.canvases.get_mut(&id)?))
    }

    fn of_client(&self, client: WebContentClientId, canvas_id: CanvasId) -> Option<&PlaceholderCanvas> {
        self.canvases
            .get(&canvas_id)
            .filter(|placeholder| placeholder.owner == client)
    }
}

impl CompositorCore {
    pub fn register_placeholder_canvas(
        &self,
        owner: WebContentClientId,
        canvas_id: CanvasId,
        token: Token,
        size: IntSize,
        is_origin_clean: bool,
    ) {
        let old = {
            let placeholders = self.placeholder_canvases.borrow();
            placeholders
                .ids
                .get(&token)
                .and_then(|id| placeholders.canvases.get(id).map(|canvas| (canvas.owner, *id)))
        };
        if let Some((old_owner, id)) = old {
            self.release_placeholder_canvas(old_owner, id);
        }
        let mut placeholders = self.placeholder_canvases.borrow_mut();
        placeholders.ids.insert(token, canvas_id);
        placeholders.canvases.insert(
            canvas_id,
            PlaceholderCanvas {
                owner,
                token,
                generation: 1,
                presented_surfaces: PresentableSurfacePool::default(),
                size,
                is_origin_clean,
            },
        );
    }

    pub fn release_placeholder_canvas(&self, client: WebContentClientId, canvas_id: CanvasId) {
        let mut placeholders = self.placeholder_canvases.borrow_mut();
        let Some(token) = placeholders.of_client(client, canvas_id).map(|canvas| canvas.token) else {
            return;
        };
        placeholders.ids.remove(&token);
        placeholders.canvases.remove(&canvas_id);
        drop(placeholders);
        self.raster.canvas_surfaces().remove(client, canvas_id);
        self.canvas_was_destroyed(client, canvas_id);
    }

    pub fn forget_placeholder_canvases_of_client(&self, client: WebContentClientId) {
        let mut placeholders = self.placeholder_canvases.borrow_mut();
        let PlaceholderCanvases { canvases, ids } = &mut *placeholders;
        canvases.retain(|_, placeholder| {
            if placeholder.owner == client {
                ids.remove(&placeholder.token);
                return false;
            }
            true
        });
    }

    /// Has the placeholder show a copy of the frame, or nothing where the OffscreenCanvas has no pixels.
    pub fn commit_placeholder_canvas(
        &self,
        token: Token,
        frame: Option<&Rc<PaintingSurface>>,
        size: IntSize,
        is_origin_clean: bool,
        now: MonotonicTime,
    ) {
        let _entered = self.enter();

        let (owner, canvas_id, owner_knows_of_it) = {
            let mut placeholders = self.placeholder_canvases.borrow_mut();
            let Some((canvas_id, placeholder)) = placeholders.for_commit(token) else {
                return;
            };
            let surfaces = self.raster.canvas_surfaces();
            if let Some(frame) = frame {
                let pool = &mut placeholder.presented_surfaces;
                let Some(surface) = self.raster.copy_into_surface_of_pool(pool, frame) else {
                    return;
                };
                surfaces.show(placeholder.owner, canvas_id, &surface);
            } else {
                surfaces.remove(placeholder.owner, canvas_id);
            }
            let owner_knows_of_it = placeholder.size == size && placeholder.is_origin_clean == is_origin_clean;
            placeholder.size = size;
            placeholder.is_origin_clean = is_origin_clean;
            placeholder.generation = placeholder.generation.wrapping_add(1);
            (placeholder.owner, canvas_id, owner_knows_of_it)
        };

        // The contexts that drew the placeholder last show its new pixels next.
        self.note_canvas_changes(owner, &[canvas_id], now);
        let context_ids: Vec<CompositorContextId> = self
            .contexts_of_client(owner)
            .map(|(context_id, _)| context_id)
            .filter(|&context_id| {
                self.presenting_of(context_id)
                    .is_some_and(|presenting| presenting.borrow().draws_canvas(canvas_id.0))
            })
            .collect();
        for context_id in context_ids {
            self.present_changed_live_content(context_id, now);
        }
        self.canvas_captures
            .borrow_mut()
            .placeholder_was_committed(owner, canvas_id, now);
        self.capture_due_canvas_frames(now);
        self.finish_entry(now);

        if !owner_knows_of_it {
            let message = PlaceholderCanvasCommitted {
                canvas_id,
                size,
                origin_clean: is_origin_clean,
            };
            self.host.post_to_web_content(owner, message);
        }
    }

    /// Answers the size of what was read, and whether the frame of the placeholder is origin-clean.
    pub fn read_placeholder_canvas_pixels(
        &self,
        client: WebContentClientId,
        canvas_id: CanvasId,
        known_generation: u64,
        rect: IntRect,
        pixels: Option<&SharedMemory>,
    ) -> (Option<IntSize>, bool, u64) {
        let placeholders = self.placeholder_canvases.borrow();
        let Some(placeholder) = placeholders.of_client(client, canvas_id) else {
            return (None, false, 0);
        };
        if known_generation == placeholder.generation {
            return (
                Some(placeholder.size),
                placeholder.is_origin_clean,
                placeholder.generation,
            );
        };
        let size = pixels.and_then(|pixels| self.read_back_placeholder_canvas(client, canvas_id, rect, pixels));
        (size, placeholder.is_origin_clean, placeholder.generation)
    }

    fn read_back_placeholder_canvas(
        &self,
        client: WebContentClientId,
        canvas_id: CanvasId,
        rect: IntRect,
        pixels: &dyn MappedMemory,
    ) -> Option<IntSize> {
        self.raster.read_back_surface(
            &self
                .raster
                .canvas_surfaces()
                .surface_of_webgl_or_placeholder_canvas(client, canvas_id)?,
            rect,
            Gfx_AlphaType::Premultiplied,
            Web_Bindings_PredefinedColorSpace::Srgb,
            pixels,
        )
    }

    /// The size of the frame that a capture of the placeholder reads, if the client may read it.
    pub(super) fn placeholder_canvas_size_for_capture(
        &self,
        client: WebContentClientId,
        canvas_id: CanvasId,
    ) -> Option<IntSize> {
        let placeholders = self.placeholder_canvases.borrow();
        let placeholder = placeholders.of_client(client, canvas_id)?;
        // NB: The owner hears that a frame committed from another process tainted the placeholder only after the commit.
        if !placeholder.is_origin_clean {
            return None;
        }
        let surface = self
            .raster
            .canvas_surfaces()
            .surface_of_webgl_or_placeholder_canvas(client, canvas_id);
        Some(surface.map_or(placeholder.size, |surface| surface.size()))
    }

    pub(super) fn read_back_placeholder_canvas_for_capture(
        &self,
        client: WebContentClientId,
        canvas_id: CanvasId,
        size: IntSize,
        pixels: &dyn MappedMemory,
    ) -> Option<IntSize> {
        if self
            .raster
            .canvas_surfaces()
            .surface_of_webgl_or_placeholder_canvas(client, canvas_id)
            .is_some()
        {
            let rect = IntRect::new(0, 0, size.width, size.height);
            return self.read_back_placeholder_canvas(client, canvas_id, rect, pixels);
        }
        // A placeholder shows transparent black until a frame is committed to it.
        pixels.fill_with_zeros();
        Some(size)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn another_token_cannot_commit_to_the_placeholder() {
        let mut placeholders = PlaceholderCanvases::default();
        let token = Token { high: 1, low: 2 };
        let id = CanvasId(7);
        placeholders.ids.insert(token, id);
        placeholders.canvases.insert(
            id,
            PlaceholderCanvas {
                owner: WebContentClientId(1),
                token,
                generation: 1,
                presented_surfaces: PresentableSurfacePool::default(),
                size: IntSize::default(),
                is_origin_clean: true,
            },
        );
        assert!(placeholders.for_commit(Token { high: 3, low: 2 }).is_none());
        assert!(placeholders.for_commit(Token { high: 1, low: 3 }).is_none());
        assert_eq!(placeholders.for_commit(token).map(|(id, _)| id), Some(id));
    }
}
