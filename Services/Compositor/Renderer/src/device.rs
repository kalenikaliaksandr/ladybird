/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! The GPU device the renderer draws with.

use std::io::Write;
use std::sync::Arc;
use std::task::{Context, Poll, Waker};
use std::time::Duration;

/// Which adapter the renderer draws with.
pub enum AdapterChoice<'a> {
    /// The adapter that the function accepts. Else the one that LibGfx picks when it has no preference: the last
    /// discrete GPU, or else the first adapter.
    Default(&'a dyn Fn(&wgpu::Adapter) -> bool),
    /// The first adapter that runs on the CPU, such as llvmpipe.
    Software,
}

/// Opens the device and the queue on the adapter, as `wgpu::Adapter::request_device()` does, for a caller that needs
/// more of the backend than wgpu asks for. Gives None to have the device opened as usual.
pub type OpenDevice<'a> =
    &'a dyn Fn(&wgpu::Adapter, &wgpu::DeviceDescriptor<'_>) -> Option<Result<(wgpu::Device, wgpu::Queue), String>>;

/// The adapter, and the device and queue that the renderer opened on it.
#[derive(Clone)]
pub struct GpuDevice {
    pub adapter: wgpu::Adapter,
    pub device: wgpu::Device,
    pub queue: wgpu::Queue,
}

/// How the allocator of wgpu takes device memory, for `GpuDevice::create()` and for callers that open the device in
/// another way.
///
/// The allocator takes blocks of device memory for each memory type and places resources in them. It keeps the last
/// block of each type that it used, also when the block is empty, and wgpu puts a small buffer into two types as it
/// opens the device. A resource larger than a block gets memory of its own. With this range, the first block of a type
/// has 4 MiB, the second 8 MiB and each later one 16 MiB; the blocks of the types that the CPU writes have half that,
/// but at least 4 MiB. So an idle device holds 8 MiB of blocks, where blocks of 16 MiB held 24 MiB.
///
/// Larger blocks keep more room that no resource uses: the blocks of 128 MiB that wgpu takes for speed, or blocks that
/// grow to 64 MiB, stay held by a few small resources after a frame with much data or a resize. Smaller blocks cost
/// time where textures of the size of a window come and go, because the kernel fills each new block with zeros. With
/// blocks of 8 MiB, each such texture took a new block, and a resize of a window of 1280x900 took 13 to 25% more time
/// on the CPU. With blocks of 4 MiB, the 81 steps of a resize from 800x600 to 2560x1440 and back, with new textures at
/// each step, took 40 ms of system time against 23 ms. From the third block on, a block of 16 MiB holds three textures
/// of a window of 1280x900, as before, and that resize takes the same time as with blocks of 16 MiB.
pub fn memory_hints() -> wgpu::MemoryHints {
    wgpu::MemoryHints::Manual {
        suballocated_device_memory_block_size: (4 << 20)..(16 << 20),
    }
}

/// The limits that the renderer asks for, for `GpuDevice::create()` and for callers that open the device in another way.
///
/// A 2D renderer needs no compute and no storage buffers, so it asks for what WebGL 2 has. Only its textures can be as
/// large as the adapter allows. D3D12 makes one shader-visible heap for `max_non_sampler_bindings` views as it opens the
/// device, and wgpu's default of 1,000,000 views took 28.5 MiB of video memory on a Radeon RX 9070 XT. A bind group
/// holds its views in the heap while it lives, a few for each texture and list of the renderer, so 65,536 views leave
/// room for tens of thousands of textures; all scenes of the check harness draw with 2,048. Other backends do not use
/// this limit.
pub fn limits(adapter: &wgpu::Adapter) -> wgpu::Limits {
    wgpu::Limits {
        max_non_sampler_bindings: 65_536,
        ..wgpu::Limits::downlevel_webgl2_defaults().using_resolution(adapter.limits())
    }
}

/// The color that the self-check clears to. Each channel converts to a float and back without a change.
const SELF_CHECK_COLOR: [u8; 4] = [0x33, 0x66, 0x99, 0xff];

impl GpuDevice {
    /// Opens a device on the adapter that `choice` names, through `open` where it is given. A system without a usable
    /// adapter gives an error.
    pub fn create(choice: AdapterChoice<'_>, open: Option<OpenDevice<'_>>) -> Result<Self, String> {
        let instance = wgpu::Instance::new(wgpu::InstanceDescriptor {
            backends: wgpu::Backends::PRIMARY,
            // wgpu validates each call in every build. Debug builds also turn on the driver's validation layer, where
            // the system has it, and pass labels to the driver.
            flags: if cfg!(debug_assertions) {
                wgpu::InstanceFlags::DEBUG | wgpu::InstanceFlags::VALIDATION
            } else {
                wgpu::InstanceFlags::empty()
            },
            ..wgpu::InstanceDescriptor::new_without_display_handle()
        });

        let adapters = ready_now(instance.enumerate_adapters(wgpu::Backends::PRIMARY))?;
        let adapter = match choice {
            AdapterChoice::Software => adapters
                .into_iter()
                .find(|adapter| adapter.get_info().device_type == wgpu::DeviceType::Cpu),
            AdapterChoice::Default(is_preferred) => {
                let index = adapters
                    .iter()
                    .position(is_preferred)
                    .or_else(|| {
                        adapters
                            .iter()
                            .rposition(|adapter| adapter.get_info().device_type == wgpu::DeviceType::DiscreteGpu)
                    })
                    .unwrap_or(0);
                adapters.into_iter().nth(index)
            }
        };
        let adapter = adapter.ok_or("No GPU adapter fits")?;

        // Dual-source blending, where the adapter has it, lets the renderer draw LCD masks, see
        // `Renderer::supports_lcd_masks()`.
        let descriptor = wgpu::DeviceDescriptor {
            label: Some("Compositor"),
            required_features: adapter.features() & wgpu::Features::DUAL_SOURCE_BLENDING,
            required_limits: limits(&adapter),
            memory_hints: memory_hints(),
            ..Default::default()
        };
        let opened = match open.and_then(|open| open(&adapter, &descriptor)) {
            Some(opened) => opened,
            None => ready_now(adapter.request_device(&descriptor))?.map_err(|error| error.to_string()),
        };
        let (device, queue) = opened.map_err(|error| format!("Unable to open the device: {error}"))?;

        // Without a handler, wgpu panics on an error that no error scope catches.
        device.on_uncaptured_error(Arc::new(|error: wgpu::Error| {
            let _ = writeln!(std::io::stderr(), "Compositor: wgpu error: {error}");
        }));
        // A lost device cannot be recovered in place, so the Compositor exits and the Browser relaunches it, as it
        // does when Skia loses its GPU context.
        device.set_device_lost_callback(|reason, message| {
            if reason == wgpu::DeviceLostReason::Destroyed {
                return;
            }
            let _ = writeln!(
                std::io::stderr(),
                "Compositor: The wgpu device was lost ({message}), so the Compositor exits to be relaunched"
            );
            // SAFETY: _Exit() takes no pointers. It ends the process without the exit handlers, which can run into
            //         the state of other threads.
            unsafe { _Exit(1) }
        });

        Ok(Self { adapter, device, queue })
    }

    /// Clears a small texture through a render pass and reads it back. Gives the color of each texel when they all
    /// have the color that was cleared to, or else an error that names the first texel that does not.
    pub fn self_check(&self) -> Result<[u8; 4], String> {
        const SIZE: u32 = 4;
        let extent = wgpu::Extent3d {
            width: SIZE,
            height: SIZE,
            depth_or_array_layers: 1,
        };
        let texture = self.device.create_texture(&wgpu::TextureDescriptor {
            label: Some("Self-check"),
            size: extent,
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Rgba8Unorm,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
            view_formats: &[],
        });
        let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
        let bytes_per_row = wgpu::COPY_BYTES_PER_ROW_ALIGNMENT;
        let buffer = self.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("Self-check"),
            size: u64::from(bytes_per_row * SIZE),
            usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
            mapped_at_creation: false,
        });

        let mut encoder = self
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor::default());
        let [r, g, b, a] = SELF_CHECK_COLOR.map(|channel| f64::from(channel) / 255.0);
        drop(encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
            label: Some("Self-check"),
            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                view: &view,
                depth_slice: None,
                resolve_target: None,
                ops: wgpu::Operations {
                    load: wgpu::LoadOp::Clear(wgpu::Color { r, g, b, a }),
                    store: wgpu::StoreOp::Store,
                },
            })],
            depth_stencil_attachment: None,
            timestamp_writes: None,
            occlusion_query_set: None,
            multiview_mask: None,
        }));
        encoder.copy_texture_to_buffer(
            texture.as_image_copy(),
            wgpu::TexelCopyBufferInfo {
                buffer: &buffer,
                layout: wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(bytes_per_row),
                    rows_per_image: None,
                },
            },
            extent,
        );
        let submission = self.queue.submit([encoder.finish()]);

        let (sender, receiver) = std::sync::mpsc::channel();
        buffer.map_async(wgpu::MapMode::Read, .., move |result| {
            let _ = sender.send(result);
        });
        self.device
            .poll(wgpu::PollType::Wait {
                submission_index: Some(submission),
                timeout: Some(Duration::from_secs(5)),
            })
            .map_err(|error| format!("Waiting for the GPU failed: {error}"))?;
        receiver
            .try_recv()
            .map_err(|_| "The buffer was not mapped".to_string())?
            .map_err(|error| format!("Mapping the buffer failed: {error}"))?;

        let bytes = buffer
            .get_mapped_range(..)
            .map_err(|error| format!("Reading the buffer failed: {error}"))?;
        for row in bytes.chunks(bytes_per_row as usize) {
            for texel in row[..(SIZE * 4) as usize].as_chunks::<4>().0 {
                if *texel != SELF_CHECK_COLOR {
                    return Err(format!(
                        "Read back {texel:02x?}, but cleared to {SELF_CHECK_COLOR:02x?}"
                    ));
                }
            }
        }
        Ok(SELF_CHECK_COLOR)
    }
}

unsafe extern "C" {
    fn _Exit(status: std::ffi::c_int) -> !;
}

/// The output of a future that is ready the first time it is polled, as wgpu's are on every backend but the web's.
fn ready_now<F: Future>(future: F) -> Result<F::Output, String> {
    match std::pin::pin!(future).poll(&mut Context::from_waker(Waker::noop())) {
        Poll::Ready(output) => Ok(output),
        Poll::Pending => Err("wgpu did not answer at once".to_string()),
    }
}
