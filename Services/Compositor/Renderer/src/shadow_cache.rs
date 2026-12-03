/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! The cache of the blurred regions of shadows, which lives across draw lists and frames.
//!
//! A shadow that the cache can serve reads its blurred coverage from a region of one page, a texture of one byte per
//! texel, and is drawn by the fill pipelines, so that it joins the batch of the fills around it. A list places the
//! regions that the cache does not hold yet, and draws their shapes into two scratch textures. The flush then makes the
//! new regions of all lists of the frame in one set of passes, before the work of the frame: the shapes, the averages
//! of the shapes that were drawn at full resolution, the blurs along x into the second scratch texture, and the blurs
//! along y into the page, or back into the first scratch texture, from which each region is then copied into the page,
//! see `PageWrites`. See `Renderer::record_shadow_regions()`.
//!
//! A region holds what the job of the shadow in shadow.rs makes, so a shadow from the cache gives the pixels of a
//! shadow whose list makes its own region. Its key holds all that its texels depend on, see shadow.rs.
//!
//! The page and the scratch textures are made on first use and kept until `trim()`. When a new region does not fit
//! into the page, the regions that no list of the pending frame reads go, the least recently used first. The new
//! regions of a frame fit one scratch texture; a shadow whose region does not fit any more, or does not fit the page,
//! has its region made by its list, as without the cache.

use crate::blur::{self, BlurFormat, BlurInstance, PooledTexture};
use crate::draw::IntRect;
use crate::renderer::MaskStep;
use guillotiere::{AllocId, AtlasAllocator, size2};
use std::collections::HashMap;
use std::collections::hash_map::RandomState;
use std::hash::BuildHasher;

/// The side of the page, at most. 4 MiB of texels.
const PAGE_SIDE: u32 = 2048;

/// The side of each scratch texture, at most: the texels of new regions that one frame makes. 1 MiB of texels each.
const SCRATCH_SIDE: u32 = 1024;

/// The key of a region: the kind of its shape and what the texels depend on, as numbers, see shadow.rs.
pub(crate) type CacheKey = [u64; 8];

/// A region of the page.
struct Entry {
    place: IntRect,
    allocation: AllocId,
    /// The number of the last frame that read the region.
    last_use: u64,
}

/// What the cache did since the renderer was made.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ShadowCacheCounters {
    /// Regions that a shadow found in the cache.
    pub hits: u64,
    /// Regions that the cache placed and made.
    pub made: u64,
    /// Regions that went to make room.
    pub evictions: u64,
    /// Regions that did not fit the page or the scratch textures of the frame.
    pub refused: u64,
}

/// The new regions of the pending frame, which the flush makes.
pub(crate) struct NewRegions {
    /// Where the shapes at the level of their region go in the first scratch texture, and the shapes at full
    /// resolution, which a pass then averages, in the second. The regions come in any order of sizes, which rows of
    /// shelves would pack poorly.
    places: AtlasAllocator,
    staging: AtlasAllocator,
    /// The draws of the shapes into the first scratch texture, and of the shapes at full resolution into the second.
    pub(crate) shapes: Vec<MaskStep>,
    pub(crate) staged_shapes: Vec<MaskStep>,
    /// The draws that come before the shapes of each of the two textures where the device needs them, see
    /// `Batches::push_mask_zero()`.
    pub(crate) zeros: Vec<MaskStep>,
    pub(crate) staged_zeros: Vec<MaskStep>,
    /// The averages of the shapes at full resolution, into the first texture; the blurs along x, from the first texture
    /// into the second; and the blurs along y, from the second texture into the page, or back into the first texture.
    pub(crate) prepares: Vec<BlurInstance>,
    pub(crate) horizontal: Vec<BlurInstance>,
    pub(crate) vertical: Vec<BlurInstance>,
    /// With `PageWrites::Copies`, the copies of the blurred regions: from their rect in the first scratch texture to
    /// their rect in the page.
    pub(crate) copies: Vec<(IntRect, IntRect)>,
}

impl NewRegions {
    fn new(side: u32) -> Self {
        Self {
            places: AtlasAllocator::new(size2(side as i32, side as i32)),
            staging: AtlasAllocator::new(size2(side as i32, side as i32)),
            shapes: Vec::new(),
            staged_shapes: Vec::new(),
            zeros: Vec::new(),
            staged_zeros: Vec::new(),
            prepares: Vec::new(),
            horizontal: Vec::new(),
            vertical: Vec::new(),
            copies: Vec::new(),
        }
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.vertical.is_empty()
    }
}

/// Where a new region goes: in the page, in the first scratch texture, and for a shape drawn at full resolution, in
/// the second.
#[derive(Clone, Copy, Debug)]
pub(crate) struct NewPlace {
    pub(crate) page: IntRect,
    pub(crate) scratch: IntRect,
    pub(crate) staging: Option<IntRect>,
}

/// How the blurred regions of a frame reach the page.
///
/// On a Radeon 780M, a page that was a render target lost blocks of 4 by 2 texels of new regions now and then. The
/// blocks kept the texels of the region that was there before, for as long as the cache held the new region: 7 to 9 of
/// 200,000 regions with a draw into the page, and 9 of 200,000 with a copy into it. A page that only takes copies lost
/// none of 1,000,000 regions. The scratch textures, which each pass clears, lost none in all of these.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PageWrites {
    /// The blur along y draws each region into the page, which is a render target: one draw call for all regions.
    Draws,
    /// The blur along y draws each region back into the first scratch texture, and a copy then puts it into the page,
    /// which is not a render target. A copy took about 1.8 us in the flush and 1.7 us of the GPU on that Radeon.
    Copies,
}

impl PageWrites {
    /// The choice for a device, which the renderer makes once: copies on a GPU of AMD.
    pub(crate) fn for_device(device: &wgpu::Device) -> Self {
        if crate::frame::is_amd(device) {
            Self::Copies
        } else {
            Self::Draws
        }
    }
}

/// The page and the scratch textures.
struct Textures {
    page: PooledTexture,
    scratch: [PooledTexture; 2],
}

pub(crate) struct ShadowCache {
    pub(crate) enabled: bool,
    pub(crate) page_writes: PageWrites,
    textures: Option<Textures>,
    allocator: AtlasAllocator,
    entries: HashMap<CacheKey, Entry>,
    /// The number of the pending frame, which grows at each flush. The regions that it reads are not evicted.
    frame: u64,
    /// The keys of the hash of the texels of shapes, random for each renderer.
    hash_keys: RandomState,
    /// Set when the room of the page is in pieces, see `allocate()`.
    start_over: bool,
    pub(crate) new: NewRegions,
    pub(crate) counters: ShadowCacheCounters,
}

impl ShadowCache {
    pub(crate) fn new(page_writes: PageWrites) -> Self {
        Self {
            enabled: true,
            page_writes,
            textures: None,
            allocator: AtlasAllocator::new(size2(1, 1)),
            entries: HashMap::new(),
            frame: 0,
            hash_keys: RandomState::new(),
            start_over: false,
            new: NewRegions::new(1),
            counters: ShadowCacheCounters::default(),
        }
    }

    /// Makes the page and the scratch textures if they do not exist yet, at most `max_side` texels on a side. Returns
    /// true if it made them.
    pub(crate) fn make_textures(
        &mut self,
        device: &wgpu::Device,
        layout: &wgpu::BindGroupLayout,
        sampler: &wgpu::Sampler,
        max_side: u32,
    ) -> bool {
        if self.textures.is_some() {
            return false;
        }
        use wgpu::TextureUsages as Usages;
        let make = |side: u32, usage| {
            blur::create_pooled_texture(device, layout, sampler, BlurFormat::Mask, (side, side), usage)
        };
        let (page_side, scratch_side) = (PAGE_SIDE.min(max_side), SCRATCH_SIDE.min(max_side));
        // The passes draw into the scratch textures. They draw into the page too, or it only takes copies from them.
        let (page, scratch) = match self.page_writes {
            PageWrites::Draws => (blur::POOL_USAGES, blur::POOL_USAGES),
            PageWrites::Copies => (
                Usages::TEXTURE_BINDING | Usages::COPY_DST,
                blur::POOL_USAGES | Usages::COPY_SRC,
            ),
        };
        self.textures = Some(Textures {
            page: make(page_side, page),
            scratch: [make(scratch_side, scratch), make(scratch_side, scratch)],
        });
        self.allocator = AtlasAllocator::new(size2(page_side as i32, page_side as i32));
        self.new = NewRegions::new(scratch_side);
        true
    }

    pub(crate) fn page(&self) -> Option<&PooledTexture> {
        self.textures.as_ref().map(|textures| &textures.page)
    }

    pub(crate) fn scratch(&self) -> Option<&[PooledTexture; 2]> {
        self.textures.as_ref().map(|textures| &textures.scratch)
    }

    /// The largest side of a region at its level, and of a shape at full resolution: the side of a scratch texture.
    pub(crate) fn max_region_side(&self) -> u32 {
        self.scratch().map_or(0, |scratch| scratch[0].size().0)
    }

    /// A hasher of the texels of shapes, for their keys.
    pub(crate) fn hasher(&self) -> std::collections::hash_map::DefaultHasher {
        self.hash_keys.build_hasher()
    }

    /// The place of the region of the key if the cache holds it, which the pending frame then reads.
    pub(crate) fn find(&mut self, key: &CacheKey) -> Option<IntRect> {
        let frame = self.frame;
        let entry = self.entries.get_mut(key)?;
        entry.last_use = frame;
        self.counters.hits += 1;
        Some(entry.place)
    }

    /// Places a new region of `size` texels, and the shape at full resolution of `staging` texels if it has one. Makes
    /// room in the page where needed. Returns None if the region does not fit the page or the scratch textures.
    pub(crate) fn place(&mut self, key: CacheKey, size: (u32, u32), staging: Option<(u32, u32)>) -> Option<NewPlace> {
        let placed = self.try_place(size, staging);
        match placed {
            Some((place, allocation)) => {
                self.entries.insert(
                    key,
                    Entry {
                        place: place.page,
                        allocation,
                        last_use: self.frame,
                    },
                );
                self.counters.made += 1;
                Some(place)
            }
            None => {
                self.counters.refused += 1;
                None
            }
        }
    }

    fn try_place(&mut self, (width, height): (u32, u32), staging: Option<(u32, u32)>) -> Option<(NewPlace, AllocId)> {
        let side = self.max_region_side();
        if width == 0 || height == 0 || width > side || height > side {
            return None;
        }
        let rect_at = |corner: guillotiere::Point, (width, height): (u32, u32)| {
            IntRect::new(corner.x, corner.y, width as i32, height as i32)
        };
        // The scratch textures first, so that a region that does not fit them evicts nothing from the page.
        let scratch = self.new.places.allocate(size2(width as i32, height as i32))?;
        let staged = match staging {
            Some(size) => match self.new.staging.allocate(size2(size.0 as i32, size.1 as i32)) {
                Some(allocation) => Some((allocation.id, rect_at(allocation.rectangle.min, size))),
                None => {
                    self.new.places.deallocate(scratch.id);
                    return None;
                }
            },
            None => None,
        };
        let Some(allocation) = self.allocate(width, height) else {
            self.new.places.deallocate(scratch.id);
            if let Some((id, _)) = staged {
                self.new.staging.deallocate(id);
            }
            return None;
        };
        let place = NewPlace {
            page: rect_at(allocation.rectangle.min, (width, height)),
            scratch: rect_at(scratch.rectangle.min, (width, height)),
            staging: staged.map(|(_, rect)| rect),
        };
        Some((place, allocation.id))
    }

    /// Allocates room in the page. Where none is left, drops the regions that the pending frame does not read, the
    /// least recently used first, until the room is there and a quarter of the page is free again, so that the next new
    /// regions do not sort the regions again: a frame of 200 new regions in a full page took 1.7 ms in render() with one
    /// region at a time.
    fn allocate(&mut self, width: u32, height: u32) -> Option<guillotiere::Allocation> {
        let size = size2(width as i32, height as i32);
        if let Some(allocation) = self.allocator.allocate(size) {
            return Some(allocation);
        }
        let mut evictable: Vec<(u64, CacheKey)> = self
            .entries
            .iter()
            .filter(|(_, entry)| entry.last_use < self.frame)
            .map(|(key, entry)| (entry.last_use, *key))
            .collect();
        evictable.sort_unstable_by_key(|(last_use, _)| *last_use);
        let page = self.allocator.size();
        let quarter = i64::from(page.width) * i64::from(page.height) / 4;
        let mut freed = 0;
        for (_, key) in evictable {
            if let Some(entry) = self.entries.remove(&key) {
                self.allocator.deallocate(entry.allocation);
                self.counters.evictions += 1;
                freed += i64::from(entry.place.width) * i64::from(entry.place.height);
            }
            if freed >= quarter
                && let Some(allocation) = self.allocator.allocate(size)
            {
                return Some(allocation);
            }
        }
        if let Some(allocation) = self.allocator.allocate(size) {
            return Some(allocation);
        }
        // The allocator merges a freed rect only with free rects of the same cut, so after many evictions its free
        // room can stay in pieces: with one region of 312 by 312 texels left in a page of 2048, a region of 314 did not
        // fit. Without regions that the pending frame reads, it starts over now; else after the frame.
        if self.entries.is_empty() {
            self.allocator.clear();
            return self.allocator.allocate(size);
        }
        self.start_over = true;
        None
    }

    /// Takes the new regions of the pending frame, for the flush to record their passes.
    pub(crate) fn take_new(&mut self) -> NewRegions {
        let side = self.max_region_side().max(1);
        std::mem::replace(&mut self.new, NewRegions::new(side))
    }

    /// Ends the pending frame, after the flush. Drops all regions where the room of the page is in pieces, see
    /// `allocate()`.
    pub(crate) fn end_frame(&mut self) {
        self.frame += 1;
        if self.start_over {
            self.start_over = false;
            self.counters.evictions += self.entries.len() as u64;
            self.entries.clear();
            self.allocator.clear();
        }
    }

    /// The bytes of the page and of the scratch textures.
    pub(crate) fn bytes(&self) -> u64 {
        self.textures.as_ref().map_or(0, |textures| {
            textures.page.bytes() + textures.scratch.iter().map(PooledTexture::bytes).sum::<u64>()
        })
    }

    /// Drops the textures and all regions. The pending frame must have no new regions.
    pub(crate) fn trim(&mut self) {
        self.textures = None;
        self.entries.clear();
        self.allocator = AtlasAllocator::new(size2(1, 1));
        self.new = NewRegions::new(1);
    }

    /// The regions that the cache holds.
    pub(crate) fn len(&self) -> usize {
        self.entries.len()
    }
}
