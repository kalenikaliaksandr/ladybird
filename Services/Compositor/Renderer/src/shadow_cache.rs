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
//! The page starts at FIRST_PAGE_SIDE. When a new region does not fit, the regions that no pending list reads go,
//! the least recently used first. A region wider than the page requests a larger page. Where
//! the regions of the last RECENT_FRAMES frames take more than half of the page, the page also doubles its side, up to
//! PAGE_SIDE, before the first list of the next frame that reads it: the flush copies the old page into the new one
//! before it makes new regions, and the regions keep their places. A large page goes when recent use fits a small
//! page again, or when the renderer is idle.
//! The scratch textures are made by the first flush that makes new regions, and go once no frame made new regions for
//! SCRATCH_KEEP_TIME, or at `trim()` and `Renderer::release_idle()`. The new regions of a frame fit one scratch
//! texture.

use crate::blur::{self, BlurFormat, BlurInstance, PooledTexture};
use crate::draw::IntRect;
use crate::renderer::MaskStep;
use guillotiere::{AllocId, AtlasAllocator, size2};
use std::collections::HashMap;
use std::collections::hash_map::RandomState;
use std::hash::BuildHasher;
use std::time::{Duration, Instant};

/// The side of the page, at most, 4 MiB of texels, and its first side, 256 KiB of texels. A page of 512 holds the
/// regions of about ten cards of 200 by 80 pixels with a blur of 12 pixels.
const PAGE_SIDE: u32 = 2048;
const FIRST_PAGE_SIDE: u32 = 512;

/// The side of each scratch texture, at most: the texels of new regions that one frame makes. 1 MiB of texels each.
pub(crate) const SCRATCH_SIDE: u32 = 1024;

/// A page grows where the regions that this many frames read take more than half of it, see `ShadowCache::allocate()`.
/// Regions that come back every few frames, as those of shapes at a few sub-pixel places in a resize, then stay.
const RECENT_FRAMES: u64 = 16;

/// The scratch textures go once no frame made new regions for this long, see `ShadowCache::end_frame()`.
const SCRATCH_KEEP_TIME: Duration = Duration::from_secs(2);

/// The key of a region: the kind of its shape and what the texels depend on, as numbers, see shadow.rs.
pub(crate) type CacheKey = [u64; 8];

/// A region of the page.
struct Entry {
    place: IntRect,
    allocation: AllocId,
    /// The number of the last frame that read the region.
    last_use: u64,
    last_list: u64,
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
    /// Times an existing page was replaced by a larger one.
    pub growths: u64,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum PlacementFailure {
    Refused,
    Grow,
    Pressure,
    BatchFull,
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
    /// Chunks reuse the second scratch texture after the other prepares.
    pub(crate) chunks: Vec<(Vec<MaskStep>, BlurInstance)>,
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
            chunks: Vec::new(),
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
/// On radv, a page that was a render target lost blocks of 4 by 2 texels of new regions now and then: the blocks kept
/// the texels of the region that was there before. A page that only takes copies lost none, and neither did the
/// scratch textures, which each pass clears. So radv takes copies.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PageWrites {
    /// The blur along y draws each region into the page, which is a render target: one draw call for all regions.
    Draws,
    /// The blur along y draws each region back into the first scratch texture, and a copy then puts it into the page,
    /// which is not a render target.
    Copies,
}

impl Maker {
    fn make(&self, side: u32, usage: wgpu::TextureUsages) -> PooledTexture {
        blur::create_pooled_texture(
            &self.device,
            &self.layout,
            &self.sampler,
            BlurFormat::Mask,
            (side, side),
            usage,
        )
    }
}

/// What the cache needs to make its textures.
struct Maker {
    device: wgpu::Device,
    layout: wgpu::BindGroupLayout,
    sampler: wgpu::Sampler,
}

pub(crate) struct ShadowCache {
    pub(crate) page_writes: PageWrites,
    maker: Maker,
    /// The largest side of the page and the side of the scratch textures, for the limits of the device.
    max_page_side: u32,
    scratch_side: u32,
    page: Option<PooledTexture>,
    scratch: Option<[PooledTexture; 2]>,
    /// The page before it grew, which the next flush copies into the new page first.
    old_page: Option<PooledTexture>,
    /// The side requested for the next page, or zero.
    grow_to: u32,
    /// Whether a list of the pending frame reads the page or placed a region in it, which keeps the page as it is.
    read_in_frame: bool,
    /// When a flush last made new regions.
    scratch_used_at: Instant,
    allocator: AtlasAllocator,
    entries: HashMap<CacheKey, Entry>,
    /// The number of the pending frame, which grows at each flush. The regions that it reads are not evicted.
    frame: u64,
    list: u64,
    retry_placement: bool,
    retry_scratch: bool,
    /// The keys of the hash of the texels of shapes, random for each renderer.
    hash_keys: RandomState,
    /// Set when the room of the page is in pieces, see `allocate()`.
    start_over: bool,
    pub(crate) new: NewRegions,
    pub(crate) counters: ShadowCacheCounters,
}

impl ShadowCache {
    pub(crate) fn new(
        device: &wgpu::Device,
        layout: &wgpu::BindGroupLayout,
        sampler: &wgpu::Sampler,
        max_side: u32,
        page_writes: PageWrites,
    ) -> Self {
        Self {
            page_writes,
            maker: Maker {
                device: device.clone(),
                layout: layout.clone(),
                sampler: sampler.clone(),
            },
            max_page_side: PAGE_SIDE.min(max_side),
            scratch_side: SCRATCH_SIDE.min(max_side),
            page: None,
            scratch: None,
            old_page: None,
            grow_to: 0,
            read_in_frame: false,
            scratch_used_at: Instant::now(),
            allocator: AtlasAllocator::new(size2(1, 1)),
            entries: HashMap::new(),
            frame: 0,
            list: 0,
            retry_placement: false,
            retry_scratch: false,
            hash_keys: RandomState::new(),
            start_over: false,
            new: NewRegions::new(1),
            counters: ShadowCacheCounters::default(),
        }
    }

    pub(crate) fn begin_list(&mut self, retry_placement: bool) -> bool {
        self.list += 1;
        self.retry_placement = retry_placement;
        self.retry_scratch = retry_placement && !self.new.is_empty();
        self.make_page()
    }

    /// Makes or grows the page before any pending list reads it. Returns true if the bind group must change.
    fn make_page(&mut self) -> bool {
        let side = match &self.page {
            None => self.grow_to.max(FIRST_PAGE_SIDE.min(self.max_page_side)),
            Some(_) if self.grow_to != 0 && !self.read_in_frame && self.old_page.is_none() => self.grow_to,
            Some(_) => return false,
        };
        self.grow_to = 0;
        // The passes draw into the page, or it only takes copies from the scratch textures. A page that grows is copied
        // into the next one.
        let usage = match self.page_writes {
            PageWrites::Draws => blur::POOL_USAGES | wgpu::TextureUsages::COPY_SRC,
            PageWrites::Copies => {
                wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST | wgpu::TextureUsages::COPY_SRC
            }
        };
        let page = self.maker.make(side, usage);
        match self.page.replace(page) {
            Some(old) => {
                self.allocator.grow(size2(side as i32, side as i32));
                self.old_page = (!self.entries.is_empty()).then_some(old);
                self.counters.growths += 1;
            }
            None => {
                self.allocator = AtlasAllocator::new(size2(side as i32, side as i32));
                self.new = NewRegions::new(self.scratch_side);
            }
        }
        true
    }

    pub(crate) fn page(&self) -> Option<&PooledTexture> {
        self.page.as_ref()
    }

    fn has_large_page(&self) -> bool {
        self.page.as_ref().is_some_and(|page| page.size().0 > FIRST_PAGE_SIDE)
    }

    /// Makes a new page of the same size, into which the next flush copies the page and its regions, where no list of
    /// the pending frame reads the page and no copy waits. Returns true if the page changed, as `make_page()` does.
    pub(crate) fn move_page(&mut self) -> bool {
        let Some(page) = &self.page else {
            return false;
        };
        if self.read_in_frame || self.old_page.is_some() {
            return false;
        }
        let new_page = self.maker.make(page.size().0, page.texture.usage());
        self.old_page = self.page.replace(new_page);
        true
    }

    /// The page and the scratch textures, for the passes of the new regions of a flush. Makes the scratch textures if
    /// they do not exist. None without a page.
    pub(crate) fn region_textures(&mut self) -> Option<(&PooledTexture, &[PooledTexture; 2])> {
        self.scratch_used_at = Instant::now();
        let usage = match self.page_writes {
            PageWrites::Draws => blur::POOL_USAGES,
            PageWrites::Copies => blur::POOL_USAGES | wgpu::TextureUsages::COPY_SRC,
        };
        let (maker, side) = (&self.maker, self.scratch_side);
        let scratch = self
            .scratch
            .get_or_insert_with(|| [maker.make(side, usage), maker.make(side, usage)]);
        Some((self.page.as_ref()?, scratch))
    }

    /// The size of each scratch texture.
    pub(crate) fn scratch_size(&self) -> (u32, u32) {
        (self.scratch_side, self.scratch_side)
    }

    /// Whether the next flush has work of the cache: new regions, or the copy of the page before it grew.
    pub(crate) fn has_work(&self) -> bool {
        !self.new.is_empty() || self.old_page.is_some()
    }

    /// Takes the page before the page grew, which the flush copies into the new page.
    pub(crate) fn take_old_page(&mut self) -> Option<PooledTexture> {
        self.old_page.take()
    }

    /// The largest side of a region at its level, and of a shape at full resolution: the side of a scratch texture.
    pub(crate) fn max_region_side(&self) -> u32 {
        self.scratch_side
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
        entry.last_list = self.list;
        self.read_in_frame = true;
        self.counters.hits += 1;
        Some(entry.place)
    }

    /// Places a new region of `size` texels, and the shape at full resolution of `staging` texels if it has one. Makes
    /// room in the page where needed.
    pub(crate) fn place(
        &mut self,
        key: CacheKey,
        size: (u32, u32),
        staging: Option<(u32, u32)>,
    ) -> Result<NewPlace, PlacementFailure> {
        match self.try_place(size, staging) {
            Ok((place, allocation)) => {
                self.entries.insert(
                    key,
                    Entry {
                        place: place.page,
                        allocation,
                        last_use: self.frame,
                        last_list: self.list,
                    },
                );
                self.counters.made += 1;
                self.read_in_frame = true;
                Ok(place)
            }
            Err(reason) => {
                self.counters.refused += u64::from(reason == PlacementFailure::Refused);
                Err(reason)
            }
        }
    }

    fn try_place(
        &mut self,
        (width, height): (u32, u32),
        staging: Option<(u32, u32)>,
    ) -> Result<(NewPlace, AllocId), PlacementFailure> {
        let side = self.max_region_side();
        let fits = |(w, h): (u32, u32)| w.min(h) > 0 && w.max(h) <= side;
        if !fits((width, height)) || staging.is_some_and(|size| !fits(size)) {
            return Err(PlacementFailure::Refused);
        }
        let required = width.max(height);
        if required > self.allocator.size().width as u32 {
            self.grow_to = self.grow_to.max(required.next_power_of_two().min(self.max_page_side));
            // Check that the larger page has room beside the regions the list already uses.
            if self.read_in_frame && self.grow_to < self.max_page_side {
                let mut grown = self.allocator.clone();
                grown.grow(size2(self.grow_to as i32, self.grow_to as i32));
                for entry in self.entries.values().filter(|entry| entry.last_list != self.list) {
                    grown.deallocate(entry.allocation);
                }
                if grown.allocate(size2(width as i32, height as i32)).is_none() {
                    self.grow_to = (self.grow_to * 2).min(self.max_page_side);
                }
            }
            if !self.make_page() {
                return Err(if self.retry_placement {
                    PlacementFailure::Grow
                } else {
                    PlacementFailure::BatchFull
                });
            }
        }
        let rect_at = |corner: guillotiere::Point, (width, height): (u32, u32)| {
            IntRect::new(corner.x, corner.y, width as i32, height as i32)
        };
        // The scratch textures first, so that a region that does not fit them evicts nothing from the page.
        let scratch_full = if self.retry_scratch {
            PlacementFailure::Pressure
        } else {
            PlacementFailure::BatchFull
        };
        let scratch = self
            .new
            .places
            .allocate(size2(width as i32, height as i32))
            .ok_or(scratch_full)?;
        let staged = match staging {
            Some(size) => match self.new.staging.allocate(size2(size.0 as i32, size.1 as i32)) {
                Some(allocation) => Some((allocation.id, rect_at(allocation.rectangle.min, size))),
                None => {
                    self.new.places.deallocate(scratch.id);
                    return Err(scratch_full);
                }
            },
            None => None,
        };
        let allocation = self.allocate(width, height).inspect_err(|_| {
            self.new.places.deallocate(scratch.id);
            if let Some((id, _)) = staged {
                self.new.staging.deallocate(id);
            }
        })?;
        let place = NewPlace {
            page: rect_at(allocation.rectangle.min, (width, height)),
            scratch: rect_at(scratch.rectangle.min, (width, height)),
            staging: staged.map(|(_, rect)| rect),
        };
        Ok((place, allocation.id))
    }

    /// Allocates room in the page. Where none is left, drops the regions that the pending frame does not read, the
    /// least recently used first, until the room is there and a quarter of the page is free again, so that the next new
    /// regions do not sort the regions again.
    fn allocate(&mut self, width: u32, height: u32) -> Result<guillotiere::Allocation, PlacementFailure> {
        let size = size2(width as i32, height as i32);
        if let Some(allocation) = self.allocator.allocate(size) {
            return Ok(allocation);
        }
        // A page that can grow, and whose regions that the last RECENT_FRAMES frames read take more than half of it,
        // grows before the next frame reads it. Regions that this frame does not read go now, so that this frame
        // draws its shadows from the cache where they fit.
        let page = self.allocator.size();
        if page.width < self.max_page_side as i32
            && self.recent_texels() * 2 > i64::from(page.width) * i64::from(page.height)
        {
            self.grow_to = self.grow_to.max((page.width as u32 * 2).min(self.max_page_side));
        }
        let mut evictable: Vec<(u64, CacheKey)> = self
            .entries
            .iter()
            .filter(|(_, entry)| entry.last_use < self.frame)
            .map(|(key, entry)| (entry.last_use, *key))
            .collect();
        evictable.sort_unstable_by_key(|(last_use, _)| *last_use);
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
                return Ok(allocation);
            }
        }
        if let Some(allocation) = self.allocator.allocate(size) {
            return Ok(allocation);
        }
        // The allocator merges a freed rect only with free rects of the same cut, so after many evictions its free
        // room can stay in pieces: with one region of 312 by 312 texels left in a page of 2048, a region of 314 did not
        // fit. Without regions that the pending frame reads, it starts over now; else after the frame.
        if self.entries.is_empty() {
            self.allocator.clear();
            return self.allocator.allocate(size).ok_or(PlacementFailure::Refused);
        }
        if self.retry_placement {
            if self.grow_to != 0 {
                return Err(PlacementFailure::Grow);
            }
            if self
                .entries
                .values()
                .any(|entry| entry.last_use == self.frame && entry.last_list != self.list)
            {
                return Err(PlacementFailure::Pressure);
            }
            if page.width < self.max_page_side as i32 {
                self.grow_to = (page.width as u32 * 2).min(self.max_page_side);
                return Err(PlacementFailure::Grow);
            }
        }
        if page.width < self.max_page_side as i32 {
            self.grow_to = self.grow_to.max((page.width as u32 * 2).min(self.max_page_side));
        }
        self.start_over = true;
        Err(PlacementFailure::BatchFull)
    }

    fn recent_entries(&self) -> impl Iterator<Item = &Entry> {
        self.entries
            .values()
            .filter(|entry| self.frame - entry.last_use <= RECENT_FRAMES)
    }

    fn recent_texels(&self) -> i64 {
        self.recent_entries()
            .map(|entry| i64::from(entry.place.width) * i64::from(entry.place.height))
            .sum()
    }

    /// Takes the new regions of the pending frame, for the flush to record their passes.
    pub(crate) fn take_new(&mut self) -> NewRegions {
        let side = self.max_region_side().max(1);
        std::mem::replace(&mut self.new, NewRegions::new(side))
    }

    /// Ends the pending frame, after the flush. Drops all regions where the room of the page is in pieces, see
    /// `allocate()`, and the scratch textures where no frame made new regions for SCRATCH_KEEP_TIME.
    pub(crate) fn end_frame(&mut self) -> bool {
        self.frame += 1;
        self.read_in_frame = false;
        if self.scratch_used_at.elapsed() >= SCRATCH_KEEP_TIME {
            self.scratch = None;
        }
        if self.start_over {
            self.start_over = false;
            self.counters.evictions += self.entries.len() as u64;
            self.entries.clear();
            self.allocator.clear();
        } else if self.grow_to == 0
            && self.has_large_page()
            && self.recent_texels() * 2 <= i64::from(FIRST_PAGE_SIDE).pow(2)
            && self
                .recent_entries()
                .all(|entry| entry.place.width.max(entry.place.height) <= FIRST_PAGE_SIDE as i32)
        {
            self.counters.evictions += self.entries.len() as u64;
            self.trim();
            return true;
        }
        false
    }

    /// The bytes of the page, and of the page before it grew until the flush copies it.
    pub(crate) fn page_bytes(&self) -> u64 {
        self.page.iter().chain(&self.old_page).map(PooledTexture::bytes).sum()
    }

    /// The bytes of the scratch textures.
    pub(crate) fn scratch_bytes(&self) -> u64 {
        self.scratch.iter().flatten().map(PooledTexture::bytes).sum()
    }

    /// Drops the scratch textures and a large page, keeping the side needed when draws resume.
    pub(crate) fn release_idle(&mut self) {
        self.scratch = None;
        if self.has_large_page() {
            let side = self.grow_to.max(self.allocator.size().width as u32);
            self.trim();
            self.grow_to = side;
        }
    }

    /// Drops the textures and all regions. The pending frame must have no new regions.
    pub(crate) fn trim(&mut self) {
        self.page = None;
        self.scratch = None;
        self.old_page = None;
        self.grow_to = 0;
        self.entries.clear();
        self.allocator = AtlasAllocator::new(size2(1, 1));
        self.new = NewRegions::new(1);
    }

    /// The regions that the cache holds.
    pub(crate) fn len(&self) -> usize {
        self.entries.len()
    }
}
