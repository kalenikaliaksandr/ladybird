/*
 * Copyright (c) 2026-present, the Ladybird developers.
 *
 * SPDX-License-Identifier: BSD-2-Clause
 */

//! Opening the device of the renderer that composites through wgpu, and checking that it draws.

use compositor_renderer::device::{AdapterChoice, GpuDevice};
use compositor_renderer::wgpu;

/// Opens the device on the GPU that `preferred_device_identity` names, as LibGfx names it, or on the one that Skia
/// would pick without it. Logs the device that opened, or why none did.
pub fn create(preferred_device_identity: &[u8], use_software_adapter: bool) -> Option<GpuDevice> {
    let is_preferred = |adapter: &wgpu::Adapter| {
        !preferred_device_identity.is_empty() && device_identity(adapter).as_deref() == Some(preferred_device_identity)
    };
    let choice = if use_software_adapter {
        AdapterChoice::Software
    } else {
        AdapterChoice::Default(&is_preferred)
    };
    match GpuDevice::create(choice) {
        Ok(device) => {
            let wgpu::AdapterInfo {
                name,
                device_type,
                backend,
                driver,
                driver_info,
                ..
            } = device.adapter.get_info();
            ak::warnln!(
                "Compositor: Opened a wgpu device on {name} ({device_type:?}, {backend}, {driver} {driver_info})"
            );
            Some(device)
        }
        Err(error) => {
            ak::warnln!("Compositor: Unable to open a wgpu device, so the Compositor paints without it: {error}");
            None
        }
    }
}

pub fn log_self_check(device: &GpuDevice, sandboxed: bool) {
    let when = if sandboxed { "in" } else { "before" };
    match device.self_check() {
        Ok(texel) => ak::warnln!("Compositor: The wgpu self-check {when} the sandbox passed, read back {texel:02x?}"),
        Err(error) => ak::warnln!("Compositor: The wgpu self-check {when} the sandbox failed: {error}"),
    }
}

/// What `Gfx::gpu_device_identity_of()` gives for the Vulkan device of the adapter: its device UUID, then its driver
/// UUID.
#[cfg(any(target_os = "linux", target_os = "freebsd", target_os = "android"))]
fn device_identity(adapter: &wgpu::Adapter) -> Option<Vec<u8>> {
    // SAFETY: Reading the properties of the physical device leaves the adapter as it was.
    let adapter = unsafe { adapter.as_hal::<wgpu::hal::api::Vulkan>() }?;
    let instance = adapter.shared_instance();
    if instance.instance_api_version() < ash::vk::API_VERSION_1_1 {
        return None;
    }
    let mut id_properties = ash::vk::PhysicalDeviceIDProperties::default();
    let mut properties = ash::vk::PhysicalDeviceProperties2::default().push_next(&mut id_properties);
    // SAFETY: The physical device belongs to the instance, whose version has vkGetPhysicalDeviceProperties2().
    unsafe {
        instance
            .raw_instance()
            .get_physical_device_properties2(adapter.raw_physical_device(), &mut properties);
    }
    Some([id_properties.device_uuid, id_properties.driver_uuid].concat())
}

#[cfg(not(any(target_os = "linux", target_os = "freebsd", target_os = "android")))]
fn device_identity(_: &wgpu::Adapter) -> Option<Vec<u8>> {
    None
}
