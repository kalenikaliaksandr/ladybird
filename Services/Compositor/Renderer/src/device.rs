/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! The GPU device the renderer draws with.

use crate::{frame, gpu};
use std::io::Write;
use std::sync::Arc;
use std::task::{Context, Poll, Waker};
use std::time::Duration;

/// Which adapter the renderer draws with.
pub enum AdapterChoice<'a> {
    /// The adapter that the function accepts. Else the last discrete GPU, as LibGfx picks when it has no preference,
    /// or else the first adapter that does not run on the CPU.
    Default(&'a dyn Fn(&wgpu::Adapter) -> bool),
    /// The first adapter that runs on the CPU, such as llvmpipe or WARP.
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
/// Larger blocks keep more room that no resource uses: a few small resources hold a large block after a frame with
/// much data or a resize. Smaller blocks cost time where textures of the size of a window come and go, because the
/// kernel fills each new block with zeros; from the third block on, a block of 16 MiB holds three textures of a window
/// of 1280x900.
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
/// holds its views in the heap while it lives. A heap of 262,144 views holds the views of up to 40,000 textures
/// and leaves room for draw lists. Other backends do not use this limit.
pub fn limits(adapter: &wgpu::Adapter) -> wgpu::Limits {
    wgpu::Limits {
        max_non_sampler_bindings: 262_144,
        ..wgpu::Limits::downlevel_webgl2_defaults().using_resolution(adapter.limits())
    }
}

fn instance_descriptor(backend_options: wgpu::BackendOptions) -> wgpu::InstanceDescriptor {
    wgpu::InstanceDescriptor {
        backends: wgpu::Backends::PRIMARY,
        // wgpu validates each call in every build. Debug builds also turn on the driver's validation layer, where the
        // system has it, and pass labels to the driver.
        flags: if cfg!(debug_assertions) {
            wgpu::InstanceFlags::DEBUG | wgpu::InstanceFlags::VALIDATION
        } else {
            wgpu::InstanceFlags::empty()
        },
        backend_options,
        ..wgpu::InstanceDescriptor::new_without_display_handle()
    }
}

/// Makes an instance in which D3D12 compiles shaders with `shader_compiler`. Also tells whether D3D12 started in it:
/// wgpu leaves out a backend that does not start, as D3D12 where its shader compiler does not load.
#[cfg(windows)]
fn instance_with_compiler(shader_compiler: wgpu::Dx12Compiler) -> (wgpu::Instance, bool) {
    let instance = wgpu::Instance::new(instance_descriptor(wgpu::BackendOptions {
        dx12: wgpu::Dx12BackendOptions {
            shader_compiler,
            ..Default::default()
        },
        ..Default::default()
    }));
    // SAFETY: The instance of the backend is only asked for, not used.
    let has_direct3d_12 = unsafe { instance.as_hal::<wgpu::hal::api::Dx12>() }.is_some();
    (instance, has_direct3d_12)
}

/// Makes the instance for a GPU, in which D3D12 compiles shaders with DXC from the `dxcompiler.dll` that the build puts
/// next to the executable. Where DXC does not load, D3D12 compiles them with FXC, which Windows has, but which takes
/// several times as long: seconds for the shaders of a first page.
#[cfg(windows)]
fn instance_that_compiles_with_dxc() -> wgpu::Instance {
    static LOG_FXC: std::sync::Once = std::sync::Once::new();
    let dxc_path = std::env::current_exe().ok().and_then(|executable| {
        executable
            .with_file_name("dxcompiler.dll")
            .into_os_string()
            .into_string()
            .ok()
    });
    if let Some(dxc_path) = &dxc_path {
        let (instance, has_direct3d_12) = instance_with_compiler(wgpu::Dx12Compiler::DynamicDxc {
            dxc_path: dxc_path.clone(),
        });
        if has_direct3d_12 {
            return instance;
        }
    }
    let (instance, has_direct3d_12) = instance_with_compiler(wgpu::Dx12Compiler::Fxc);
    if has_direct3d_12 {
        LOG_FXC.call_once(|| {
            let _ = writeln!(
                std::io::stderr(),
                "Compositor: Unable to load DXC from {}, so wgpu compiles shaders with FXC, which takes longer",
                dxc_path.as_deref().unwrap_or("the directory of the executable")
            );
        });
    }
    instance
}

/// The color that the self-check clears to. Each channel converts to a float and back without a change.
const SELF_CHECK_COLOR: [u8; 4] = [0x33, 0x66, 0x99, 0xff];

impl GpuDevice {
    /// Opens a device on the adapter that `choice` names, through `open` where it is given. A system without a usable
    /// adapter gives an error. The process does not exit yet when the device is lost, see `exit_when_lost()`.
    pub fn create(choice: AdapterChoice<'_>, open: Option<OpenDevice<'_>>) -> Result<Self, String> {
        // WARP, the software adapter of D3D12, runs some shaders that DXC compiles far slower than those of FXC: the
        // frame of a page with one gradient came 22 s later. So only a GPU gets DXC.
        #[cfg(windows)]
        let instance = match choice {
            AdapterChoice::Default(_) => instance_that_compiles_with_dxc(),
            AdapterChoice::Software => instance_with_compiler(wgpu::Dx12Compiler::Fxc).0,
        };
        #[cfg(not(windows))]
        let instance = wgpu::Instance::new(instance_descriptor(wgpu::BackendOptions::default()));

        let mut adapters = ready_now(instance.enumerate_adapters(wgpu::Backends::PRIMARY))?;
        let device_type = |adapter: &wgpu::Adapter| adapter.get_info().device_type;
        let adapter = match choice {
            AdapterChoice::Software => adapters
                .into_iter()
                .find(|adapter| device_type(adapter) == wgpu::DeviceType::Cpu)
                .ok_or("No adapter runs on the CPU")?,
            AdapterChoice::Default(is_preferred) => {
                // WARP is only taken as the software adapter, in an instance with FXC, also where it is preferred.
                #[cfg(windows)]
                adapters.retain(|adapter| device_type(adapter) != wgpu::DeviceType::Cpu);
                let index = adapters
                    .iter()
                    .position(is_preferred)
                    .or_else(|| {
                        adapters
                            .iter()
                            .rposition(|adapter| device_type(adapter) == wgpu::DeviceType::DiscreteGpu)
                    })
                    .or_else(|| {
                        adapters
                            .iter()
                            .position(|adapter| device_type(adapter) != wgpu::DeviceType::Cpu)
                    })
                    .ok_or("No GPU adapter fits")?;
                adapters.swap_remove(index)
            }
        };

        // Dual-source blending, where the adapter has it, lets the renderer draw LCD masks, see
        // `Renderer::supports_lcd_masks()`.
        let descriptor = wgpu::DeviceDescriptor {
            label: Some("Compositor"),
            required_features: adapter.features()
                & (wgpu::Features::DUAL_SOURCE_BLENDING | wgpu::Features::MAPPABLE_PRIMARY_BUFFERS),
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

        Ok(Self { adapter, device, queue })
    }

    /// Has the process exit when the device is lost. A lost device cannot be recovered in place, so the Compositor
    /// exits and the Browser relaunches it, as it does when Skia loses its GPU context.
    pub fn exit_when_lost(&self) {
        self.device.set_device_lost_callback(|reason, message| {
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
    }

    /// Clears a small texture through a render pass and reads it back. Gives the color of each texel when they all
    /// have the color that was cleared to, or else an error that names the first texel that does not.
    pub fn self_check(&self) -> Result<[u8; 4], String> {
        const SIZE: u32 = 4;
        let usage = wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC;
        let format = wgpu::TextureFormat::Rgba8Unorm;
        let texture = gpu::texture(&self.device, "Self-check", (SIZE, SIZE), format, usage);
        let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
        let bytes_per_row = wgpu::COPY_BYTES_PER_ROW_ALIGNMENT;
        let mut readback_usage = wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ;
        // On Vulkan both mapping usages put this buffer in the upload heap. This avoids opening a read-back
        // block that the allocator keeps after the check.
        if self.device.adapter_info().backend == wgpu::Backend::Vulkan
            && self
                .device
                .features()
                .contains(wgpu::Features::MAPPABLE_PRIMARY_BUFFERS)
        {
            readback_usage |= wgpu::BufferUsages::MAP_WRITE;
        }
        let buffer = self.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("Self-check"),
            size: u64::from(bytes_per_row * SIZE),
            usage: readback_usage,
            mapped_at_creation: false,
        });

        let mut encoder = self
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor::default());
        let [r, g, b, a] = SELF_CHECK_COLOR.map(|channel| f64::from(channel) / 255.0);
        let clear = wgpu::LoadOp::Clear(wgpu::Color { r, g, b, a });
        drop(frame::begin_render_pass(
            &mut encoder,
            "Self-check",
            &view,
            clear,
            false,
        ));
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
            texture.size(),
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
