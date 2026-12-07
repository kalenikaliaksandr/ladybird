/*
 * Copyright (c) 2024-2026, Aliaksandr Kalenik <kalenik.aliaksandr@gmail.com>
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

#pragma once

#include <AK/Error.h>
#include <AK/NonnullRefPtr.h>
#include <AK/Optional.h>
#include <AK/OwnPtr.h>
#include <AK/RefPtr.h>
#include <AK/Vector.h>
#include <Compositor/CompositorCoreRustFFI.h>
#include <Compositor/PaintingSurface.h>
#include <Compositor/PresentableSurface.h>
#include <LibGfx/Forward.h>
#include <LibGfx/SharedImage.h>
#include <LibGfx/SharedImageBuffer.h>
#include <LibGfx/Size.h>

#ifdef USE_VULKAN_DMABUF_IMAGES
#    include <LibGfx/VulkanImage.h>
#endif

#ifdef AK_OS_MACOS
#    include <LibGfx/MetalContext.h>
#endif

#ifdef USE_DIRECTX
#    include <LibGfx/D3DSharedTexture.h>
#    include <LibGfx/Direct3DContext.h>
#endif

namespace Compositor {

// A store of the kind that the backing stores of a context in the Rust core asked for: the surface frames are rendered
// into, the surface the window server shows it as, the memory it shares with the presentation, and the image the
// presentation imports it from.
struct NewBackingStore {
    NonnullRefPtr<Gfx::PaintingSurface> surface;
    RefPtr<PresentableSurface> window_server_surface;
    OwnPtr<Gfx::SharedImageBuffer> shared_image_buffer;
    Optional<Gfx::SharedImage> shared_image;
#ifdef USE_VULKAN_DMABUF_IMAGES
    // For a store of the renderer that draws through wgpu: the image that the surface is shown from, which the renderer
    // draws into.
    RefPtr<Gfx::VulkanImage> renderer_image {};
#endif
#ifdef AK_OS_MACOS
    // For a store of the renderer that draws through wgpu: a texture over the IOSurface of the store on the device of
    // the renderer, which the renderer draws into.
    OwnPtr<Gfx::MetalTexture> renderer_texture {};
#endif
#ifdef USE_DIRECTX
    // For a store of the renderer that draws through wgpu: the texture that the surface is shown from, which the
    // renderer draws into.
    RefPtr<Gfx::D3DSharedTexture> renderer_texture {};
#endif
};

// The layouts that the presentation can import shared GPU backing stores in. Any layout the GPU renders to goes while
// this is empty.
void set_presentation_drm_format_modifiers(Vector<u64>);

#ifdef USE_VULKAN_DMABUF_IMAGES
// Has shared GPU backing stores made on the device of the renderer that draws through wgpu, while Skia paints on the
// CPU. Fails where the device cannot share images.
bool make_shared_gpu_backing_stores_on_renderer_device(RustFFI::FfiRendererVulkanDevice const&);
// Has the planes of the dma-bufs of video frames imported on the device of the renderer that draws through wgpu, which
// the renderer converts the frames from, whether or not it draws the stores.
void sample_video_surfaces_on_renderer_device(RustFFI::FfiRendererVulkanDevice const&);
// The context over the device of the renderer for video frames, or null where there is none.
Gfx::VulkanContext const* vulkan_context_for_video_surfaces();
#endif
#ifdef USE_DIRECTX
// Has shared GPU backing stores made on the device of the renderer that draws through wgpu, while Skia paints on the
// CPU.
void make_shared_gpu_backing_stores_on_renderer_device(RustFFI::FfiRendererDirect3DDevice const&);
// The context over the device and the queue of the renderer, or null where the renderer does not make the stores.
Gfx::Direct3DContext* direct3d_context_of_renderer_device();
#endif
// Whether shared GPU backing stores are made on the device of the renderer: images that the presentation imports, or on
// macOS, IOSurfaces with a texture over them.
bool makes_shared_gpu_backing_stores_on_renderer_device();

#ifdef AK_OS_MACOS
// Has the stores that the presentation or the window server shows made with a texture over their IOSurface on the
// device of the renderer that draws through wgpu, while Skia paints on the CPU.
void draw_stores_on_renderer_device(RustFFI::FfiRendererMetalDevice const&);
// The Metal context over the device and the queue of the renderer, or null where the renderer does not draw the stores.
Gfx::MetalContext* metal_context_of_renderer_device();
// Has textures made over the IOSurfaces of video frames on the device of the renderer that draws through wgpu, which
// the renderer converts the frames from, whether or not it draws the stores.
void sample_video_surfaces_on_renderer_device(RustFFI::FfiRendererMetalDevice const&);
// The Metal context over the device and the queue of the renderer for video frames, or null where there is none.
Gfx::MetalContext* metal_context_for_video_surfaces();
// A surface over a new IOSurface that the window server can show, with a texture over the IOSurface on the device of
// the renderer, through which the renderer draws into it.
ErrorOr<NonnullRefPtr<PresentableSurface>> create_presentable_surface_on_renderer_device(Gfx::IntSize, OwnPtr<Gfx::MetalTexture>& renderer_texture);
#endif

ErrorOr<NewBackingStore> create_backing_store(RustFFI::StoreKind, Gfx::IntSize, RefPtr<Gfx::SkiaBackendContext> const&);

// Whether something other than the compositor still holds the memory of a store, such as the window server, or the
// presentation that has yet to import it.
bool shared_image_buffer_is_in_use(Gfx::SharedImageBuffer const&);

}
