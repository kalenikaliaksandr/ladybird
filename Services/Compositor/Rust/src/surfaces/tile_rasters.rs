/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! The rasters of tiles that painters of the GPU make.
//!
//! The replay rasters the records of a tile just before the command that draws the raster: a repeated tile of a
//! background, or the tile of a pattern that a fill or a stroke paints with. A painter of the GPU paints those records
//! into a surface of their own, through a painter of the GPU on that surface, see `GpuPainter::begin_tile_raster()`.
//! That painter starts with the matrix of the raster scale and a clip of the whole raster, and has a save stack and
//! layers of its own, as for any target. Where it gives its paint up, the painter of the target gives up its paint too,
//! and Skia paints the whole target with the tile. The command that comes next draws the texture of the surface.
//!
//! A raster with a key goes into this cache, by the context, the resources, the key and the size of the raster, so that
//! later frames draw it without its records. As in the Skia player, the cache holds at most `BUDGET_BYTES`. Where a new
//! raster does not fit, the rasters that no draw used for `IDLE_TIME` go, at most once in that time, and where it still
//! does not fit, it is not kept.

use crate::raster_host::PaintingResources;
use crate::surfaces::painting_surface::PaintingSurface;
use ak::FastHasher;
use std::collections::HashMap;
use std::hash::BuildHasherDefault;
use std::rc::Rc;
use std::time::{Duration, Instant};

const BUDGET_BYTES: u64 = 32 << 20;
const IDLE_TIME: Duration = Duration::from_millis(250);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct TileRasterKey {
    pub context_id: u64,
    pub resources: PaintingResources,
    pub key: u64,
    /// The size of the raster, in pixels.
    pub width: i32,
    pub height: i32,
}

struct Entry {
    surface: Rc<PaintingSurface>,
    bytes: u64,
    last_used: Instant,
}

pub struct TileRasters {
    entries: HashMap<TileRasterKey, Entry, BuildHasherDefault<FastHasher>>,
    bytes: u64,
    swept_at: Instant,
}

impl Default for TileRasters {
    fn default() -> Self {
        Self {
            entries: HashMap::default(),
            bytes: 0,
            swept_at: Instant::now(),
        }
    }
}

impl TileRasters {
    /// The surface of the raster with the key, which a draw uses now.
    pub fn get(&mut self, key: &TileRasterKey) -> Option<Rc<PaintingSurface>> {
        let entry = self.entries.get_mut(key)?;
        entry.last_used = Instant::now();
        Some(entry.surface.clone())
    }

    /// Keeps the surface of a raster under the key, where the budget lets it.
    pub fn add(&mut self, key: TileRasterKey, surface: Rc<PaintingSurface>) {
        if let Some(entry) = self.entries.remove(&key) {
            self.bytes -= entry.bytes;
        }
        let size = surface.size();
        let bytes = size.width.max(0) as u64 * size.height.max(0) as u64 * 4;
        let now = Instant::now();
        if self.bytes + bytes > BUDGET_BYTES {
            if now.duration_since(self.swept_at) < IDLE_TIME {
                return;
            }
            self.swept_at = now;
            let mut freed = 0;
            self.entries.retain(|_, entry| {
                let keeps = now.duration_since(entry.last_used) < IDLE_TIME;
                if !keeps {
                    freed += entry.bytes;
                }
                keeps
            });
            self.bytes -= freed;
            if self.bytes + bytes > BUDGET_BYTES {
                return;
            }
        }
        self.bytes += bytes;
        self.entries.insert(
            key,
            Entry {
                surface,
                bytes,
                last_used: now,
            },
        );
    }

    /// Drops the rasters of the context, which is gone.
    pub fn forget_context(&mut self, context_id: u64) {
        let mut freed = 0;
        self.entries.retain(|key, entry| {
            let keeps = key.context_id != context_id;
            if !keeps {
                freed += entry.bytes;
            }
            keeps
        });
        self.bytes -= freed;
    }

    /// The rasters, and the bytes of their pixels.
    pub fn usage(&self) -> (usize, u64) {
        (self.entries.len(), self.bytes)
    }
}
