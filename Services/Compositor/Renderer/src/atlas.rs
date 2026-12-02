/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! Texture atlases for small images that many draws use, such as glyphs.

use crate::draw::IntRect;
use crate::renderer::{Renderer, Texture};
use guillotiere::{AllocId, AtlasAllocator, size2};

/// The size of a new page. A page grows by doubling its smaller side, up to `MAX_PAGE_SIZE` or the device limit.
const FIRST_PAGE_SIZE: u32 = 512;
const MAX_PAGE_SIZE: u32 = 4096;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AtlasFormat {
    /// One byte of coverage per texel. `Draw::DrawMask` and `Draw::DrawMaskTransformed` draw it with a color.
    Mask,
    /// Premultiplied BGRA, 4 bytes per texel, as `Renderer::upload()` takes it. `Draw::DrawTexture` draws it from
    /// `Atlas::texture()`.
    Color,
}

/// Where a region is: the page and the rect of texels in it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AtlasLocation {
    pub page: u32,
    pub rect: IntRect,
}

/// A region of an atlas. It cannot be copied, so that it is freed only once.
#[derive(Debug, PartialEq, Eq)]
pub struct AtlasRegion {
    atlas_id: u32,
    generation: u32,
    location: AtlasLocation,
    allocation: AllocId,
}

impl AtlasRegion {
    pub fn location(&self) -> AtlasLocation {
        self.location
    }
}

/// How full a page is. Eviction is up to the caller.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PageUsage {
    pub width: u32,
    pub height: u32,
    pub used_texels: u64,
    pub regions: u32,
}

struct Page {
    texture: Texture,
    allocator: AtlasAllocator,
    used_texels: u64,
    regions: u32,
}

/// A set of pages that hold regions of one format. `Renderer::create_atlas()` makes one,
/// `Renderer::allocate_in_atlas()` gives out regions and `Renderer::upload_to_atlas()` fills them.
pub struct Atlas {
    id: u32,
    /// Grows each time that `clear()` frees all regions, so that the regions of before become invalid.
    generation: u32,
    format: AtlasFormat,
    max_page_size: u32,
    pages: Vec<Page>,
}

impl std::fmt::Debug for Atlas {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Atlas")
            .field("id", &self.id)
            .field("format", &self.format)
            .field("pages", &self.pages.len())
            .finish()
    }
}

impl Atlas {
    pub fn format(&self) -> AtlasFormat {
        self.format
    }

    pub fn page_count(&self) -> usize {
        self.pages.len()
    }

    pub fn page_usage(&self, page: usize) -> Option<PageUsage> {
        let page = self.pages.get(page)?;
        Some(PageUsage {
            width: page.texture.width(),
            height: page.texture.height(),
            used_texels: page.used_texels,
            regions: page.regions,
        })
    }

    /// The texture of a page of a color atlas, for `Draw::DrawTexture`. None for a mask atlas.
    pub fn texture(&self, page: usize) -> Option<&Texture> {
        match self.format {
            AtlasFormat::Color => self.pages.get(page).map(|page| &page.texture),
            AtlasFormat::Mask => None,
        }
    }

    /// The texture of a page if the rect lies inside it.
    pub(crate) fn texture_for(&self, location: AtlasLocation) -> Option<&Texture> {
        let texture = &self.pages.get(location.page as usize)?.texture;
        let rect = location.rect;
        let inside = rect.x >= 0
            && rect.y >= 0
            && rect.width > 0
            && rect.height > 0
            && i64::from(rect.x) + i64::from(rect.width) <= i64::from(texture.width())
            && i64::from(rect.y) + i64::from(rect.height) <= i64::from(texture.height());
        inside.then_some(texture)
    }

    /// Returns true if the region was given out by this atlas and is still valid.
    fn owns(&self, region: &AtlasRegion) -> bool {
        region.atlas_id == self.id
            && region.generation == self.generation
            && (region.location.page as usize) < self.pages.len()
    }

    /// Frees a region. A region of another atlas, or of this atlas before `clear()`, is ignored.
    pub fn free(&mut self, region: AtlasRegion) {
        if !self.owns(&region) {
            return;
        }
        let page = &mut self.pages[region.location.page as usize];
        page.allocator.deallocate(region.allocation);
        let rect = region.location.rect;
        page.used_texels -= rect.width as u64 * rect.height as u64;
        page.regions -= 1;
    }

    /// Frees all regions and keeps the pages.
    pub fn clear(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        for page in &mut self.pages {
            page.allocator.clear();
            page.used_texels = 0;
            page.regions = 0;
        }
    }
}

impl Renderer {
    pub fn create_atlas(&self, format: AtlasFormat) -> Atlas {
        Atlas {
            id: self.next_atlas_id(),
            generation: 0,
            format,
            max_page_size: self.max_texture_size().min(MAX_PAGE_SIZE),
            pages: Vec::new(),
        }
    }

    /// Gives out a region of `width` by `height` texels. Tries the pages in order, then grows the last page, then adds
    /// a page. Returns None if a side is zero or larger than the largest page.
    pub fn allocate_in_atlas(&self, atlas: &mut Atlas, width: u32, height: u32) -> Option<AtlasRegion> {
        if width == 0 || height == 0 || width > atlas.max_page_size || height > atlas.max_page_size {
            return None;
        }
        for index in 0..atlas.pages.len() {
            if let Some(region) = allocate_in_page(atlas, index, width, height) {
                return Some(region);
            }
        }
        // Pages before the last are as large as they can be, because a page is only added when the last one is.
        if let Some(index) = atlas.pages.len().checked_sub(1) {
            loop {
                let page = &atlas.pages[index];
                let (old_width, old_height) = (page.texture.width(), page.texture.height());
                if old_width.max(old_height) >= atlas.max_page_size && old_width.min(old_height) >= atlas.max_page_size
                {
                    break;
                }
                let (new_width, new_height) = if old_width <= old_height {
                    ((old_width * 2).min(atlas.max_page_size), old_height)
                } else {
                    (old_width, (old_height * 2).min(atlas.max_page_size))
                };
                self.grow_page(atlas, index, new_width, new_height);
                if let Some(region) = allocate_in_page(atlas, index, width, height) {
                    return Some(region);
                }
            }
        }
        let side = FIRST_PAGE_SIZE
            .max(width.next_power_of_two())
            .max(height.next_power_of_two());
        let side = side.min(atlas.max_page_size);
        atlas.pages.push(Page {
            texture: self.create_atlas_texture(atlas.format, side, side),
            allocator: AtlasAllocator::new(size2(side as i32, side as i32)),
            used_texels: 0,
            regions: 0,
        });
        allocate_in_page(atlas, atlas.pages.len() - 1, width, height)
    }

    /// Writes the texels of a region. Row y of the region starts at `pixels[y * stride]`, with 1 byte per texel for a
    /// mask atlas and 4 for a color atlas. Returns false, and writes nothing, if the region is not valid for the atlas
    /// or the memory is too small.
    pub fn upload_to_atlas(&self, atlas: &Atlas, region: &AtlasRegion, pixels: &[u8], stride: usize) -> bool {
        if !atlas.owns(region) {
            return false;
        }
        let texture = &atlas.pages[region.location.page as usize].texture;
        let rect = region.location.rect;
        let row_size = rect.width as usize * texture.bytes_per_texel();
        if stride < row_size || pixels.len() < stride * (rect.height as usize - 1) + row_size {
            return false;
        }
        self.upload(texture, rect, pixels, stride);
        true
    }

    /// Makes the page larger and copies its texels into the new texture.
    fn grow_page(&self, atlas: &mut Atlas, index: usize, width: u32, height: u32) {
        let texture = self.create_atlas_texture(atlas.format, width, height);
        self.copy_texture(&atlas.pages[index].texture, &texture);
        let page = &mut atlas.pages[index];
        page.texture = texture;
        page.allocator.grow(size2(width as i32, height as i32));
    }
}

fn allocate_in_page(atlas: &mut Atlas, index: usize, width: u32, height: u32) -> Option<AtlasRegion> {
    let page = &mut atlas.pages[index];
    let allocation = page.allocator.allocate(size2(width as i32, height as i32))?;
    page.used_texels += u64::from(width) * u64::from(height);
    page.regions += 1;
    let min = allocation.rectangle.min;
    Some(AtlasRegion {
        atlas_id: atlas.id,
        generation: atlas.generation,
        location: AtlasLocation {
            page: index as u32,
            rect: IntRect::new(min.x, min.y, width as i32, height as i32),
        },
        allocation: allocation.id,
    })
}
