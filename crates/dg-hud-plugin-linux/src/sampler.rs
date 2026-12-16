//! Lightweight Vulkan 1×1 pixel sampler for main-thread `DgHudNative_SamplePixel`.
//!
//! Mirrors Windows' `SAMPLER_GPU` in `crates/dg-hud-plugin-win/src/imp.rs`:
//! Unity calls `DgHudNative_SamplePixel` on the main thread (from
//! `HudRaycastFilter` and mouse-wheel hit-testing), where Unity's GLX context
//! is NOT current. Importing a `dup()` of the sidecar's `OPAQUE_FD` canvas
//! into our own Vulkan device lets us copy a single 1×1 texel into a 4-byte
//! host-visible staging buffer with zero interference with Unity's render
//! thread and zero per-frame readback cost when not sampling.

use std::ffi::CStr;
use std::os::fd::{IntoRawFd, OwnedFd};

use ash::vk;
use dg_gpu::{CanvasDescriptor, CANVAS_TILING_LINEAR};

struct ImportedCanvas {
    canvas_id: u32,
    width: u32,
    height: u32,
    image: vk::Image,
    memory: vk::DeviceMemory,
}

pub struct SamplerGpu {
    _entry: ash::Entry,
    instance: ash::Instance,
    device: ash::Device,
    mem_props: vk::PhysicalDeviceMemoryProperties,
    queue: vk::Queue,
    device_uuid: [u8; 16],
    staging_buf: vk::Buffer,
    staging_mem: vk::DeviceMemory,
    staging_ptr: *const u8,
    cmd_pool: vk::CommandPool,
    cmd_buf: vk::CommandBuffer,
    fence: vk::Fence,
    canvas: Option<ImportedCanvas>,
}

unsafe impl Send for SamplerGpu {}

impl Drop for SamplerGpu {
    fn drop(&mut self) {
        unsafe {
            let _ = self.device.device_wait_idle();
            if let Some(c) = self.canvas.take() {
                self.device.destroy_image(c.image, None);
                self.device.free_memory(c.memory, None);
            }
            self.device.unmap_memory(self.staging_mem);
            self.device.destroy_buffer(self.staging_buf, None);
            self.device.free_memory(self.staging_mem, None);
            self.device.destroy_fence(self.fence, None);
            self.device.destroy_command_pool(self.cmd_pool, None);
            self.device.destroy_device(None);
            self.instance.destroy_instance(None);
        }
    }
}

impl SamplerGpu {
    pub fn create(target_uuid: [u8; 16]) -> Result<Self, String> {
        let entry = unsafe { ash::Entry::load() }.map_err(|e| format!("load libvulkan: {e}"))?;
        let app_info = vk::ApplicationInfo::default().api_version(vk::API_VERSION_1_2);
        let instance = unsafe {
            entry.create_instance(
                &vk::InstanceCreateInfo::default().application_info(&app_info),
                None,
            )
        }
        .map_err(|e| format!("vkCreateInstance: {e:?}"))?;

        let pdevs = unsafe { instance.enumerate_physical_devices() }
            .map_err(|e| format!("enumerate_physical_devices: {e:?}"))?;

        let mut chosen = None;
        for pdev in pdevs {
            let mut id_props = vk::PhysicalDeviceIDProperties::default();
            let mut props2 = vk::PhysicalDeviceProperties2::default().push_next(&mut id_props);
            unsafe { instance.get_physical_device_properties2(pdev, &mut props2) };
            let uuid = id_props.device_uuid;
            if uuid != target_uuid {
                continue;
            }
            let q_props = unsafe { instance.get_physical_device_queue_family_properties(pdev) };
            let Some(q_family) = q_props
                .iter()
                .position(|q| q.queue_flags.contains(vk::QueueFlags::TRANSFER) || q.queue_flags.contains(vk::QueueFlags::GRAPHICS))
            else {
                continue;
            };
            let exts = unsafe { instance.enumerate_device_extension_properties(pdev) }
                .unwrap_or_default();
            let has_fd = exts.iter().any(|e| {
                let s = unsafe { CStr::from_ptr(e.extension_name.as_ptr()) };
                s == ash::khr::external_memory_fd::NAME
            });
            if has_fd {
                chosen = Some((pdev, q_family as u32, uuid));
                break;
            }
        }

        let Some((pdev, q_family, device_uuid)) = chosen else {
            unsafe { instance.destroy_instance(None) };
            return Err("sampler: no Vulkan device matching canvas UUID".into());
        };

        let q_priorities = [1.0f32];
        let q_infos = [vk::DeviceQueueCreateInfo::default()
            .queue_family_index(q_family)
            .queue_priorities(&q_priorities)];
        let exts = [ash::khr::external_memory_fd::NAME.as_ptr()];
        let device = unsafe {
            instance.create_device(
                pdev,
                &vk::DeviceCreateInfo::default()
                    .queue_create_infos(&q_infos)
                    .enabled_extension_names(&exts),
                None,
            )
        }
        .map_err(|e| format!("sampler vkCreateDevice: {e:?}"))?;
        let queue = unsafe { device.get_device_queue(q_family, 0) };
        let mem_props = unsafe { instance.get_physical_device_memory_properties(pdev) };

        // 4-byte persistent host-visible staging buffer.
        let staging_buf = unsafe {
            device.create_buffer(
                &vk::BufferCreateInfo::default()
                    .size(4)
                    .usage(vk::BufferUsageFlags::TRANSFER_DST)
                    .sharing_mode(vk::SharingMode::EXCLUSIVE),
                None,
            )
        }
        .map_err(|e| format!("sampler create buffer: {e:?}"))?;
        let buf_reqs = unsafe { device.get_buffer_memory_requirements(staging_buf) };
        let buf_mem_type = find_mem_type(
            &mem_props,
            buf_reqs.memory_type_bits,
            vk::MemoryPropertyFlags::HOST_VISIBLE | vk::MemoryPropertyFlags::HOST_COHERENT,
        )
        .ok_or_else(|| "sampler: no host-visible memory type".to_string())?;
        let staging_mem = unsafe {
            device.allocate_memory(
                &vk::MemoryAllocateInfo::default()
                    .allocation_size(buf_reqs.size)
                    .memory_type_index(buf_mem_type),
                None,
            )
        }
        .map_err(|e| format!("sampler alloc staging mem: {e:?}"))?;
        unsafe { device.bind_buffer_memory(staging_buf, staging_mem, 0) }
            .map_err(|e| format!("sampler bind staging mem: {e:?}"))?;
        let staging_ptr =
            unsafe { device.map_memory(staging_mem, 0, 4, vk::MemoryMapFlags::empty()) }
                .map_err(|e| format!("sampler map staging mem: {e:?}"))? as *const u8;

        let cmd_pool = unsafe {
            device.create_command_pool(
                &vk::CommandPoolCreateInfo::default()
                    .queue_family_index(q_family)
                    .flags(vk::CommandPoolCreateFlags::RESET_COMMAND_BUFFER),
                None,
            )
        }
        .map_err(|e| format!("sampler cmd pool: {e:?}"))?;
        let cmd_buf = unsafe {
            device.allocate_command_buffers(
                &vk::CommandBufferAllocateInfo::default()
                    .command_pool(cmd_pool)
                    .level(vk::CommandBufferLevel::PRIMARY)
                    .command_buffer_count(1),
            )
        }
        .map_err(|e| format!("sampler alloc cmd buf: {e:?}"))?[0];
        let fence = unsafe { device.create_fence(&vk::FenceCreateInfo::default(), None) }
            .map_err(|e| format!("sampler fence: {e:?}"))?;

        Ok(Self {
            _entry: entry,
            instance,
            device,
            mem_props,
            queue,
            device_uuid,
            staging_buf,
            staging_mem,
            staging_ptr,
            cmd_pool,
            cmd_buf,
            fence,
            canvas: None,
        })
    }

    pub fn device_uuid(&self) -> [u8; 16] {
        self.device_uuid
    }

    pub fn import_canvas(&mut self, desc: &CanvasDescriptor, fd: OwnedFd) -> Result<(), String> {
        unsafe {
            let _ = self.device.device_wait_idle();
            if let Some(old) = self.canvas.take() {
                self.device.destroy_image(old.image, None);
                self.device.free_memory(old.memory, None);
            }
        }

        let tiling = if desc.tiling == CANVAS_TILING_LINEAR {
            vk::ImageTiling::LINEAR
        } else {
            vk::ImageTiling::OPTIMAL
        };

        let mut ext_img = vk::ExternalMemoryImageCreateInfo::default()
            .handle_types(vk::ExternalMemoryHandleTypeFlags::OPAQUE_FD);
        let img_info = vk::ImageCreateInfo::default()
            .push_next(&mut ext_img)
            .image_type(vk::ImageType::TYPE_2D)
            .format(vk::Format::R8G8B8A8_UNORM)
            .extent(vk::Extent3D {
                width: desc.width,
                height: desc.height,
                depth: 1,
            })
            .mip_levels(1)
            .array_layers(1)
            .samples(vk::SampleCountFlags::TYPE_1)
            .tiling(tiling)
            .usage(
                vk::ImageUsageFlags::COLOR_ATTACHMENT
                    | vk::ImageUsageFlags::SAMPLED
                    | vk::ImageUsageFlags::TRANSFER_SRC
                    | vk::ImageUsageFlags::TRANSFER_DST,
            )
            .sharing_mode(vk::SharingMode::EXCLUSIVE)
            .initial_layout(vk::ImageLayout::UNDEFINED);

        let image = unsafe { self.device.create_image(&img_info, None) }
            .map_err(|e| format!("sampler create image: {e:?}"))?;
        let reqs = unsafe { self.device.get_image_memory_requirements(image) };
        let mem_type = find_mem_type(
            &self.mem_props,
            reqs.memory_type_bits,
            vk::MemoryPropertyFlags::empty(),
        )
        .ok_or_else(|| {
            unsafe { self.device.destroy_image(image, None) };
            "sampler: no memory type for canvas import".to_string()
        })?;

        let raw_fd = fd.into_raw_fd();
        let mut import_fd = vk::ImportMemoryFdInfoKHR::default()
            .handle_type(vk::ExternalMemoryHandleTypeFlags::OPAQUE_FD)
            .fd(raw_fd);
        let mut dedicated = vk::MemoryDedicatedAllocateInfo::default().image(image);
        let mut alloc_info = vk::MemoryAllocateInfo::default()
            .push_next(&mut import_fd)
            .allocation_size(desc.alloc_size.max(reqs.size))
            .memory_type_index(mem_type);
        if desc.dedicated != 0 {
            alloc_info = alloc_info.push_next(&mut dedicated);
        }

        let memory = match unsafe { self.device.allocate_memory(&alloc_info, None) } {
            Ok(m) => m,
            Err(e) => {
                unsafe {
                    libc::close(raw_fd);
                    self.device.destroy_image(image, None);
                }
                return Err(format!("sampler allocate_memory(OPAQUE_FD): {e:?}"));
            }
        };

        if let Err(e) = unsafe { self.device.bind_image_memory(image, memory, 0) } {
            unsafe {
                self.device.destroy_image(image, None);
                self.device.free_memory(memory, None);
            }
            return Err(format!("sampler bind_image_memory: {e:?}"));
        }

        self.canvas = Some(ImportedCanvas {
            canvas_id: desc.canvas_id,
            width: desc.width,
            height: desc.height,
            image,
            memory,
        });
        Ok(())
    }

    /// Sample one pixel at `(x, y)` (top-down canvas coordinates) and return
    /// little-endian BGRA `u32` (`B | G<<8 | R<<16 | A<<24`) matching the
    /// macOS/Windows `DgHudNative_SamplePixel` contract.
    pub fn sample_bgra(&self, canvas_id: u32, x: i32, y: i32) -> Option<u32> {
        let c = self.canvas.as_ref()?;
        if c.canvas_id != canvas_id {
            return None;
        }
        if x < 0 || y < 0 || (x as u32) >= c.width || (y as u32) >= c.height {
            return None;
        }

        unsafe {
            self.device
                .reset_command_buffer(self.cmd_buf, vk::CommandBufferResetFlags::empty())
                .ok()?;
            self.device
                .begin_command_buffer(
                    self.cmd_buf,
                    &vk::CommandBufferBeginInfo::default()
                        .flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT),
                )
                .ok()?;

            let region = vk::BufferImageCopy {
                buffer_offset: 0,
                buffer_row_length: 0,
                buffer_image_height: 0,
                image_subresource: vk::ImageSubresourceLayers {
                    aspect_mask: vk::ImageAspectFlags::COLOR,
                    mip_level: 0,
                    base_array_layer: 0,
                    layer_count: 1,
                },
                image_offset: vk::Offset3D { x, y, z: 0 },
                image_extent: vk::Extent3D {
                    width: 1,
                    height: 1,
                    depth: 1,
                },
            };
            self.device.cmd_copy_image_to_buffer(
                self.cmd_buf,
                c.image,
                vk::ImageLayout::GENERAL,
                self.staging_buf,
                &[region],
            );
            self.device.end_command_buffer(self.cmd_buf).ok()?;
            self.device.reset_fences(&[self.fence]).ok()?;
            let submit =
                vk::SubmitInfo::default().command_buffers(std::slice::from_ref(&self.cmd_buf));
            self.device
                .queue_submit(self.queue, &[submit], self.fence)
                .ok()?;
            self.device
                .wait_for_fences(&[self.fence], true, 100_000_000)
                .ok()?;

            // Canvas is RGBA8; repack to BGRA u32 (alpha in high byte).
            let r = *self.staging_ptr.add(0) as u32;
            let g = *self.staging_ptr.add(1) as u32;
            let b = *self.staging_ptr.add(2) as u32;
            let a = *self.staging_ptr.add(3) as u32;
            Some(b | (g << 8) | (r << 16) | (a << 24))
        }
    }
}

fn find_mem_type(
    props: &vk::PhysicalDeviceMemoryProperties,
    type_bits: u32,
    required: vk::MemoryPropertyFlags,
) -> Option<u32> {
    (0..props.memory_type_count).find(|&i| {
        (type_bits & (1 << i)) != 0
            && props.memory_types[i as usize]
                .property_flags
                .contains(required)
    })
}
