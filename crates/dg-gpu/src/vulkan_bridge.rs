//! Linux Vulkan DMA-BUF → OPAQUE_FD zero-copy GPU bridge.
//!
//! Counterpart of `iosurface_bridge.rs` (macOS) and `d3d11_bridge.rs`
//! (Windows):
//!   1. Allocates ONE persistent `VK_FORMAT_R8G8B8A8_UNORM` canvas `VkImage`
//!      (`VK_IMAGE_TILING_OPTIMAL`, dedicated memory) with
//!      `VK_EXTERNAL_MEMORY_HANDLE_TYPE_OPAQUE_FD_BIT`.
//!   2. Exports the canvas memory FD once per bridge lifetime (startup +
//!      each resize); the sidecar sends it to the KSP plugin over the session
//!      Unix domain socket (`linux_ipc::CanvasServer`), where Unity's GLX
//!      render thread imports it via `GL_EXT_memory_object_fd`.
//!   3. On each `on_accelerated_paint`, imports CEF's per-frame DMA-BUF FD(s)
//!      (`VK_EXT_external_memory_dma_buf` + optional
//!      `VK_EXT_image_drm_format_modifier`), runs a fullscreen-triangle
//!      un-premultiply pass (`vulkan_unpremul_spv`, converting premultiplied
//!      BGRA8 → straight RGBA8 with 1:1 row mapping), and waits on a fence
//!      before returning so the canvas is fully visible to GLX when
//!      `io_surface_gen` advances in SHM.

use std::ffi::CStr;
use std::os::fd::{FromRawFd, IntoRawFd, OwnedFd, RawFd};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};

use ash::vk;

use crate::linux_ipc::{dup_fd, CanvasDescriptor, CANVAS_TILING_OPTIMAL};
use crate::vulkan_unpremul_spv::{UNPREMUL_FS_SPV, UNPREMUL_VS_SPV};

const DRM_FORMAT_MOD_INVALID: u64 = 0x00ff_ffff_ffff_ffff;

/// One plane of a Linux DMA-BUF delivered by CEF's `on_accelerated_paint`.
#[derive(Clone, Copy, Debug)]
pub struct DmaBufPlane {
    pub fd: RawFd,
    pub stride: u32,
    pub offset: u64,
}

/// Descriptor for an incoming CEF DMA-BUF frame.
pub struct DmaBufFrame<'a> {
    pub width: u32,
    pub height: u32,
    pub modifier: u64,
    /// True for BGRA8 (`CEF_COLOR_TYPE_BGRA_8888`), false for RGBA8.
    pub is_bgra: bool,
    pub planes: &'a [DmaBufPlane],
}

#[derive(Debug)]
pub enum VulkanBridgeError {
    UuidMismatch {
        requested: [u8; 16],
        available: Vec<(String, [u8; 16])>,
    },
    Other(String),
}

impl std::fmt::Display for VulkanBridgeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::UuidMismatch {
                requested,
                available,
            } => {
                write!(
                    f,
                    "no Vulkan device matches GL_DEVICE_UUID_EXT {} (available: {:?})",
                    format_uuid(requested),
                    available
                        .iter()
                        .map(|(n, u)| format!("{n} ({})", format_uuid(u)))
                        .collect::<Vec<_>>()
                )
            }
            Self::Other(s) => write!(f, "{s}"),
        }
    }
}

impl std::error::Error for VulkanBridgeError {}

pub fn format_uuid(u: &[u8; 16]) -> String {
    format!(
        "{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        u[0], u[1], u[2], u[3], u[4], u[5], u[6], u[7],
        u[8], u[9], u[10], u[11], u[12], u[13], u[14], u[15]
    )
}

struct ReadbackStaging {
    buffer: vk::Buffer,
    memory: vk::DeviceMemory,
    ptr: *const u8,
    size: usize,
}

unsafe impl Send for ReadbackStaging {}

struct BridgeInner {
    _entry: ash::Entry,
    instance: ash::Instance,
    device: ash::Device,
    ext_mem_fd: ash::khr::external_memory_fd::Device,
    mem_props: vk::PhysicalDeviceMemoryProperties,
    queue: vk::Queue,
    device_uuid: [u8; 16],
    has_dmabuf: bool,
    has_drm_modifier: bool,

    canvas_id: u32,
    width: u32,
    height: u32,
    alloc_size: u64,
    canvas_image: vk::Image,
    canvas_memory: vk::DeviceMemory,
    canvas_view: vk::ImageView,
    canvas_fb: vk::Framebuffer,

    render_pass: vk::RenderPass,
    desc_set_layout: vk::DescriptorSetLayout,
    pipeline_layout: vk::PipelineLayout,
    pipeline: vk::Pipeline,
    desc_pool: vk::DescriptorPool,
    desc_set: vk::DescriptorSet,
    cmd_pool: vk::CommandPool,
    cmd_buf: vk::CommandBuffer,
    fence: vk::Fence,
    readback: Mutex<Option<ReadbackStaging>>,
}

unsafe impl Send for BridgeInner {}
unsafe impl Sync for BridgeInner {}

impl Drop for BridgeInner {
    fn drop(&mut self) {
        unsafe {
            let _ = self.device.device_wait_idle();
            if let Ok(mut guard) = self.readback.lock() {
                if let Some(rb) = guard.take() {
                    self.device.unmap_memory(rb.memory);
                    self.device.destroy_buffer(rb.buffer, None);
                    self.device.free_memory(rb.memory, None);
                }
            }
            self.device.destroy_fence(self.fence, None);
            self.device.destroy_command_pool(self.cmd_pool, None);
            self.device.destroy_descriptor_pool(self.desc_pool, None);
            self.device.destroy_pipeline(self.pipeline, None);
            self.device.destroy_pipeline_layout(self.pipeline_layout, None);
            self.device.destroy_descriptor_set_layout(self.desc_set_layout, None);
            self.device.destroy_framebuffer(self.canvas_fb, None);
            self.device.destroy_render_pass(self.render_pass, None);
            self.device.destroy_image_view(self.canvas_view, None);
            self.device.destroy_image(self.canvas_image, None);
            self.device.free_memory(self.canvas_memory, None);
            self.device.destroy_device(None);
            self.instance.destroy_instance(None);
        }
    }
}

#[derive(Clone)]
pub struct VulkanBridge {
    inner: Arc<BridgeInner>,
}

impl VulkanBridge {
    /// Create a Vulkan canvas bridge at `width × height`. If `target_uuid` is
    /// `Some(uuid)` (non-zero), pins to the Vulkan physical device whose
    /// `deviceUUID` equals `uuid` so GLX `GL_EXT_memory_object_fd` import is
    /// guaranteed spec-compliant.
    pub fn create(
        width: u32,
        height: u32,
        target_uuid: Option<[u8; 16]>,
    ) -> Result<Self, VulkanBridgeError> {
        if width == 0 || height == 0 {
            return Err(VulkanBridgeError::Other(format!(
                "invalid canvas dimensions {width}x{height}"
            )));
        }

        let entry = unsafe { ash::Entry::load() }
            .map_err(|e| VulkanBridgeError::Other(format!("load libvulkan: {e}")))?;

        let app_info = vk::ApplicationInfo::default().api_version(vk::API_VERSION_1_2);
        let inst_info = vk::InstanceCreateInfo::default().application_info(&app_info);
        let instance = unsafe { entry.create_instance(&inst_info, None) }
            .map_err(|e| VulkanBridgeError::Other(format!("vkCreateInstance: {e:?}")))?;

        match Self::create_with_instance(entry, instance, width, height, target_uuid) {
            Ok(inner) => Ok(Self {
                inner: Arc::new(inner),
            }),
            Err(e) => Err(e),
        }
    }

    fn create_with_instance(
        entry: ash::Entry,
        instance: ash::Instance,
        width: u32,
        height: u32,
        target_uuid: Option<[u8; 16]>,
    ) -> Result<BridgeInner, VulkanBridgeError> {
        let pdevs = unsafe { instance.enumerate_physical_devices() }
            .map_err(|e| VulkanBridgeError::Other(format!("enumerate_physical_devices: {e:?}")))?;
        if pdevs.is_empty() {
            return Err(VulkanBridgeError::Other("no Vulkan physical devices".into()));
        }

        #[derive(Clone)]
        struct DeviceCandidate {
            pdev: vk::PhysicalDevice,
            name: String,
            uuid: [u8; 16],
            dev_type: vk::PhysicalDeviceType,
            gfx_family: u32,
            has_dmabuf: bool,
            has_drm_modifier: bool,
        }

        let mut candidates: Vec<DeviceCandidate> = Vec::new();

        for pdev in pdevs {
            let mut id_props = vk::PhysicalDeviceIDProperties::default();
            let (name, dev_type) = {
                let mut props2 = vk::PhysicalDeviceProperties2::default().push_next(&mut id_props);
                unsafe { instance.get_physical_device_properties2(pdev, &mut props2) };
                let name = unsafe { CStr::from_ptr(props2.properties.device_name.as_ptr()) }
                    .to_string_lossy()
                    .into_owned();
                (name, props2.properties.device_type)
            };

            let q_props = unsafe { instance.get_physical_device_queue_family_properties(pdev) };
            let Some(gfx_family) = q_props
                .iter()
                .position(|q| q.queue_flags.contains(vk::QueueFlags::GRAPHICS))
            else {
                continue;
            };

            let exts = unsafe { instance.enumerate_device_extension_properties(pdev) }
                .unwrap_or_default();
            let has_ext = |target: &CStr| {
                exts.iter().any(|e| {
                    let s = unsafe { CStr::from_ptr(e.extension_name.as_ptr()) };
                    s == target
                })
            };
            if !has_ext(ash::khr::external_memory_fd::NAME) {
                continue;
            }
            let has_dmabuf = has_ext(ash::ext::external_memory_dma_buf::NAME);
            let has_drm_mod = has_ext(ash::ext::image_drm_format_modifier::NAME);

            candidates.push(DeviceCandidate {
                pdev,
                name,
                uuid: id_props.device_uuid,
                dev_type,
                gfx_family: gfx_family as u32,
                has_dmabuf,
                has_drm_modifier: has_drm_mod,
            });
        }

        let chosen = if let Some(req) = target_uuid.filter(|u| u.iter().any(|&b| b != 0)) {
            if let Some(c) = candidates.iter().find(|c| c.uuid == req) {
                c.clone()
            } else {
                let avail = candidates.iter().map(|c| (c.name.clone(), c.uuid)).collect();
                unsafe { instance.destroy_instance(None) };
                return Err(VulkanBridgeError::UuidMismatch {
                    requested: req,
                    available: avail,
                });
            }
        } else {
            let rank = |t: vk::PhysicalDeviceType| match t {
                vk::PhysicalDeviceType::DISCRETE_GPU => 0,
                vk::PhysicalDeviceType::INTEGRATED_GPU => 1,
                vk::PhysicalDeviceType::VIRTUAL_GPU => 2,
                vk::PhysicalDeviceType::CPU => 3,
                _ => 4,
            };
            candidates.sort_by_key(|c| rank(c.dev_type));
            match candidates.first() {
                Some(c) => c.clone(),
                None => {
                    unsafe { instance.destroy_instance(None) };
                    return Err(VulkanBridgeError::Other(
                        "no Vulkan device supports VK_KHR_external_memory_fd".into(),
                    ));
                }
            }
        };

        let DeviceCandidate {
            pdev,
            name: dev_name,
            uuid: device_uuid,
            gfx_family,
            has_dmabuf,
            has_drm_modifier,
            ..
        } = chosen;

        let mut enabled_exts = vec![ash::khr::external_memory_fd::NAME.as_ptr()];
        if has_dmabuf {
            enabled_exts.push(ash::ext::external_memory_dma_buf::NAME.as_ptr());
        }
        if has_drm_modifier {
            enabled_exts.push(ash::ext::image_drm_format_modifier::NAME.as_ptr());
        }

        let q_priorities = [1.0f32];
        let q_infos = [vk::DeviceQueueCreateInfo::default()
            .queue_family_index(gfx_family)
            .queue_priorities(&q_priorities)];
        let dev_info = vk::DeviceCreateInfo::default()
            .queue_create_infos(&q_infos)
            .enabled_extension_names(&enabled_exts);

        let device = unsafe { instance.create_device(pdev, &dev_info, None) }.map_err(|e| {
            unsafe { instance.destroy_instance(None) };
            VulkanBridgeError::Other(format!("vkCreateDevice({dev_name}): {e:?}"))
        })?;
        let queue = unsafe { device.get_device_queue(gfx_family, 0) };
        let ext_mem_fd = ash::khr::external_memory_fd::Device::new(&instance, &device);
        let mem_props = unsafe { instance.get_physical_device_memory_properties(pdev) };

        // --- Persistent canvas VkImage (RGBA8, OPTIMAL, exportable OPAQUE_FD) ---
        let mut ext_img_info = vk::ExternalMemoryImageCreateInfo::default()
            .handle_types(vk::ExternalMemoryHandleTypeFlags::OPAQUE_FD);
        let img_info = vk::ImageCreateInfo::default()
            .push_next(&mut ext_img_info)
            .image_type(vk::ImageType::TYPE_2D)
            .format(vk::Format::R8G8B8A8_UNORM)
            .extent(vk::Extent3D {
                width,
                height,
                depth: 1,
            })
            .mip_levels(1)
            .array_layers(1)
            .samples(vk::SampleCountFlags::TYPE_1)
            .tiling(vk::ImageTiling::OPTIMAL)
            .usage(
                vk::ImageUsageFlags::COLOR_ATTACHMENT
                    | vk::ImageUsageFlags::SAMPLED
                    | vk::ImageUsageFlags::TRANSFER_SRC
                    | vk::ImageUsageFlags::TRANSFER_DST,
            )
            .sharing_mode(vk::SharingMode::EXCLUSIVE)
            .initial_layout(vk::ImageLayout::UNDEFINED);

        let canvas_image = unsafe { device.create_image(&img_info, None) }
            .map_err(|e| VulkanBridgeError::Other(format!("create canvas image: {e:?}")))?;
        let reqs = unsafe { device.get_image_memory_requirements(canvas_image) };

        let mem_type = find_memory_type(
            &mem_props,
            reqs.memory_type_bits,
            vk::MemoryPropertyFlags::DEVICE_LOCAL,
        )
        .or_else(|| {
            find_memory_type(
                &mem_props,
                reqs.memory_type_bits,
                vk::MemoryPropertyFlags::empty(),
            )
        })
        .ok_or_else(|| VulkanBridgeError::Other("no suitable memory type for canvas".into()))?;

        let mut export_alloc = vk::ExportMemoryAllocateInfo::default()
            .handle_types(vk::ExternalMemoryHandleTypeFlags::OPAQUE_FD);
        let mut dedicated_alloc = vk::MemoryDedicatedAllocateInfo::default().image(canvas_image);
        let alloc_info = vk::MemoryAllocateInfo::default()
            .push_next(&mut export_alloc)
            .push_next(&mut dedicated_alloc)
            .allocation_size(reqs.size)
            .memory_type_index(mem_type);

        let canvas_memory = unsafe { device.allocate_memory(&alloc_info, None) }
            .map_err(|e| VulkanBridgeError::Other(format!("allocate canvas memory: {e:?}")))?;
        unsafe { device.bind_image_memory(canvas_image, canvas_memory, 0) }
            .map_err(|e| VulkanBridgeError::Other(format!("bind canvas memory: {e:?}")))?;

        let view_info = vk::ImageViewCreateInfo::default()
            .image(canvas_image)
            .view_type(vk::ImageViewType::TYPE_2D)
            .format(vk::Format::R8G8B8A8_UNORM)
            .subresource_range(vk::ImageSubresourceRange {
                aspect_mask: vk::ImageAspectFlags::COLOR,
                base_mip_level: 0,
                level_count: 1,
                base_array_layer: 0,
                layer_count: 1,
            });
        let canvas_view = unsafe { device.create_image_view(&view_info, None) }
            .map_err(|e| VulkanBridgeError::Other(format!("create canvas view: {e:?}")))?;

        // --- Render pass: clears to transparent black, transitions final layout -> GENERAL ---
        // Clearing to (0,0,0,0) ensures that during a brief resize transient
        // (when an in-flight CEF frame is smaller than the new canvas), the
        // uncovered margin stays transparent instead of stale pixels.
        let color_attachment = vk::AttachmentDescription::default()
            .format(vk::Format::R8G8B8A8_UNORM)
            .samples(vk::SampleCountFlags::TYPE_1)
            .load_op(vk::AttachmentLoadOp::CLEAR)
            .store_op(vk::AttachmentStoreOp::STORE)
            .stencil_load_op(vk::AttachmentLoadOp::DONT_CARE)
            .stencil_store_op(vk::AttachmentStoreOp::DONT_CARE)
            .initial_layout(vk::ImageLayout::UNDEFINED)
            .final_layout(vk::ImageLayout::GENERAL);
        let color_ref = vk::AttachmentReference {
            attachment: 0,
            layout: vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL,
        };
        let subpass = vk::SubpassDescription::default()
            .pipeline_bind_point(vk::PipelineBindPoint::GRAPHICS)
            .color_attachments(std::slice::from_ref(&color_ref));
        let dependency = vk::SubpassDependency::default()
            .src_subpass(vk::SUBPASS_EXTERNAL)
            .dst_subpass(0)
            .src_stage_mask(vk::PipelineStageFlags::COLOR_ATTACHMENT_OUTPUT)
            .dst_stage_mask(vk::PipelineStageFlags::COLOR_ATTACHMENT_OUTPUT)
            .dst_access_mask(vk::AccessFlags::COLOR_ATTACHMENT_WRITE);
        let rp_info = vk::RenderPassCreateInfo::default()
            .attachments(std::slice::from_ref(&color_attachment))
            .subpasses(std::slice::from_ref(&subpass))
            .dependencies(std::slice::from_ref(&dependency));
        let render_pass = unsafe { device.create_render_pass(&rp_info, None) }
            .map_err(|e| VulkanBridgeError::Other(format!("create render pass: {e:?}")))?;

        let fb_info = vk::FramebufferCreateInfo::default()
            .render_pass(render_pass)
            .attachments(std::slice::from_ref(&canvas_view))
            .width(width)
            .height(height)
            .layers(1);
        let canvas_fb = unsafe { device.create_framebuffer(&fb_info, None) }
            .map_err(|e| VulkanBridgeError::Other(format!("create framebuffer: {e:?}")))?;

        // --- Descriptor layout + Pipeline (fullscreen triangle un-premultiply) ---
        let binding = vk::DescriptorSetLayoutBinding::default()
            .binding(0)
            .descriptor_type(vk::DescriptorType::SAMPLED_IMAGE)
            .descriptor_count(1)
            .stage_flags(vk::ShaderStageFlags::FRAGMENT);
        let dsl_info =
            vk::DescriptorSetLayoutCreateInfo::default().bindings(std::slice::from_ref(&binding));
        let desc_set_layout = unsafe { device.create_descriptor_set_layout(&dsl_info, None) }
            .map_err(|e| VulkanBridgeError::Other(format!("create descriptor set layout: {e:?}")))?;

        let pl_info = vk::PipelineLayoutCreateInfo::default()
            .set_layouts(std::slice::from_ref(&desc_set_layout));
        let pipeline_layout = unsafe { device.create_pipeline_layout(&pl_info, None) }
            .map_err(|e| VulkanBridgeError::Other(format!("create pipeline layout: {e:?}")))?;

        let vs_mod = unsafe {
            device.create_shader_module(
                &vk::ShaderModuleCreateInfo::default().code(UNPREMUL_VS_SPV),
                None,
            )
        }
        .map_err(|e| VulkanBridgeError::Other(format!("create VS shader module: {e:?}")))?;
        let fs_mod = unsafe {
            device.create_shader_module(
                &vk::ShaderModuleCreateInfo::default().code(UNPREMUL_FS_SPV),
                None,
            )
        }
        .map_err(|e| VulkanBridgeError::Other(format!("create FS shader module: {e:?}")))?;

        let entry_name = c"main";
        let stages = [
            vk::PipelineShaderStageCreateInfo::default()
                .stage(vk::ShaderStageFlags::VERTEX)
                .module(vs_mod)
                .name(entry_name),
            vk::PipelineShaderStageCreateInfo::default()
                .stage(vk::ShaderStageFlags::FRAGMENT)
                .module(fs_mod)
                .name(entry_name),
        ];
        let vertex_input = vk::PipelineVertexInputStateCreateInfo::default();
        let input_assembly = vk::PipelineInputAssemblyStateCreateInfo::default()
            .topology(vk::PrimitiveTopology::TRIANGLE_LIST);
        let viewport_state = vk::PipelineViewportStateCreateInfo::default()
            .viewport_count(1)
            .scissor_count(1);
        let rasterizer = vk::PipelineRasterizationStateCreateInfo::default()
            .polygon_mode(vk::PolygonMode::FILL)
            .cull_mode(vk::CullModeFlags::NONE)
            .front_face(vk::FrontFace::CLOCKWISE)
            .line_width(1.0);
        let multisample = vk::PipelineMultisampleStateCreateInfo::default()
            .rasterization_samples(vk::SampleCountFlags::TYPE_1);
        let blend_att = vk::PipelineColorBlendAttachmentState::default()
            .blend_enable(false)
            .color_write_mask(vk::ColorComponentFlags::RGBA);
        let color_blend = vk::PipelineColorBlendStateCreateInfo::default()
            .attachments(std::slice::from_ref(&blend_att));
        let dyn_states = [vk::DynamicState::VIEWPORT, vk::DynamicState::SCISSOR];
        let dynamic_state =
            vk::PipelineDynamicStateCreateInfo::default().dynamic_states(&dyn_states);

        let gp_info = vk::GraphicsPipelineCreateInfo::default()
            .stages(&stages)
            .vertex_input_state(&vertex_input)
            .input_assembly_state(&input_assembly)
            .viewport_state(&viewport_state)
            .rasterization_state(&rasterizer)
            .multisample_state(&multisample)
            .color_blend_state(&color_blend)
            .dynamic_state(&dynamic_state)
            .layout(pipeline_layout)
            .render_pass(render_pass)
            .subpass(0);

        let pipelines = unsafe {
            device.create_graphics_pipelines(vk::PipelineCache::null(), &[gp_info], None)
        };
        unsafe {
            device.destroy_shader_module(vs_mod, None);
            device.destroy_shader_module(fs_mod, None);
        }
        let pipeline = pipelines
            .map_err(|(_, e)| VulkanBridgeError::Other(format!("create pipeline: {e:?}")))?[0];

        // --- Descriptor pool + single reusable descriptor set ---
        let pool_size = vk::DescriptorPoolSize {
            ty: vk::DescriptorType::SAMPLED_IMAGE,
            descriptor_count: 1,
        };
        let dp_info = vk::DescriptorPoolCreateInfo::default()
            .max_sets(1)
            .pool_sizes(std::slice::from_ref(&pool_size));
        let desc_pool = unsafe { device.create_descriptor_pool(&dp_info, None) }
            .map_err(|e| VulkanBridgeError::Other(format!("create desc pool: {e:?}")))?;
        let ds_alloc = vk::DescriptorSetAllocateInfo::default()
            .descriptor_pool(desc_pool)
            .set_layouts(std::slice::from_ref(&desc_set_layout));
        let desc_set = unsafe { device.allocate_descriptor_sets(&ds_alloc) }
            .map_err(|e| VulkanBridgeError::Other(format!("alloc desc set: {e:?}")))?[0];

        // --- Command pool + buffer + fence ---
        let cp_info = vk::CommandPoolCreateInfo::default()
            .queue_family_index(gfx_family)
            .flags(vk::CommandPoolCreateFlags::RESET_COMMAND_BUFFER);
        let cmd_pool = unsafe { device.create_command_pool(&cp_info, None) }
            .map_err(|e| VulkanBridgeError::Other(format!("create cmd pool: {e:?}")))?;
        let cb_alloc = vk::CommandBufferAllocateInfo::default()
            .command_pool(cmd_pool)
            .level(vk::CommandBufferLevel::PRIMARY)
            .command_buffer_count(1);
        let cmd_buf = unsafe { device.allocate_command_buffers(&cb_alloc) }
            .map_err(|e| VulkanBridgeError::Other(format!("alloc cmd buf: {e:?}")))?[0];
        let fence = unsafe { device.create_fence(&vk::FenceCreateInfo::default(), None) }
            .map_err(|e| VulkanBridgeError::Other(format!("create fence: {e:?}")))?;

        let canvas_id = next_canvas_id();
        eprintln!(
            "[dg-gpu] vulkan bridge ready: device={dev_name} uuid={} canvas_id=0x{canvas_id:08x} \
             {width}x{height} alloc={} dmabuf={has_dmabuf} drm_mod={has_drm_modifier}",
            format_uuid(&device_uuid),
            reqs.size
        );

        Ok(BridgeInner {
            _entry: entry,
            instance,
            device,
            ext_mem_fd,
            mem_props,
            queue,
            device_uuid,
            has_dmabuf,
            has_drm_modifier,
            canvas_id,
            width,
            height,
            alloc_size: reqs.size,
            canvas_image,
            canvas_memory,
            canvas_view,
            canvas_fb,
            render_pass,
            desc_set_layout,
            pipeline_layout,
            pipeline,
            desc_pool,
            desc_set,
            cmd_pool,
            cmd_buf,
            fence,
            readback: Mutex::new(None),
        })
    }

    pub fn canvas_id(&self) -> u32 {
        self.inner.canvas_id
    }

    pub fn width(&self) -> u32 {
        self.inner.width
    }

    pub fn height(&self) -> u32 {
        self.inner.height
    }

    pub fn device_uuid(&self) -> [u8; 16] {
        self.inner.device_uuid
    }

    pub fn descriptor(&self) -> CanvasDescriptor {
        CanvasDescriptor::ok(
            self.inner.canvas_id,
            self.inner.width,
            self.inner.height,
            self.inner.alloc_size,
            CANVAS_TILING_OPTIMAL,
            true,
            self.inner.device_uuid,
        )
    }

    /// Export a fresh `OPAQUE_FD` referring to the persistent canvas memory.
    pub fn export_canvas_fd(&self) -> Result<OwnedFd, String> {
        let info = vk::MemoryGetFdInfoKHR::default()
            .memory(self.inner.canvas_memory)
            .handle_type(vk::ExternalMemoryHandleTypeFlags::OPAQUE_FD);
        let raw = unsafe { self.inner.ext_mem_fd.get_memory_fd(&info) }
            .map_err(|e| format!("vkGetMemoryFdKHR(OPAQUE_FD) failed: {e:?}"))?;
        Ok(unsafe { OwnedFd::from_raw_fd(raw) })
    }

    /// Import CEF's per-frame DMA-BUF, run the un-premultiply pass into the
    /// persistent RGBA8 canvas image, wait for completion, and release the
    /// transient DMA-BUF import.
    pub fn blit_from_dmabuf(&self, frame: &DmaBufFrame<'_>) -> Result<(), String> {
        if frame.planes.is_empty() || frame.width == 0 || frame.height == 0 {
            return Err("empty DMA-BUF frame".into());
        }
        if !self.inner.has_dmabuf {
            return Err("Vulkan device lacks VK_EXT_external_memory_dma_buf".into());
        }
        let dev = &self.inner.device;

        let src_format = if frame.is_bgra {
            vk::Format::B8G8R8A8_UNORM
        } else {
            vk::Format::R8G8B8A8_UNORM
        };

        let use_modifier = self.inner.has_drm_modifier && frame.modifier != DRM_FORMAT_MOD_INVALID;
        let plane_layouts: Vec<vk::SubresourceLayout> = frame
            .planes
            .iter()
            .map(|p| vk::SubresourceLayout {
                offset: p.offset,
                size: 0,
                row_pitch: p.stride as u64,
                array_pitch: 0,
                depth_pitch: 0,
            })
            .collect();

        let mut ext_img = vk::ExternalMemoryImageCreateInfo::default()
            .handle_types(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT);
        let mut drm_mod = vk::ImageDrmFormatModifierExplicitCreateInfoEXT::default()
            .drm_format_modifier(frame.modifier)
            .plane_layouts(&plane_layouts);

        let mut img_info = vk::ImageCreateInfo::default()
            .push_next(&mut ext_img)
            .image_type(vk::ImageType::TYPE_2D)
            .format(src_format)
            .extent(vk::Extent3D {
                width: frame.width,
                height: frame.height,
                depth: 1,
            })
            .mip_levels(1)
            .array_layers(1)
            .samples(vk::SampleCountFlags::TYPE_1)
            .tiling(if use_modifier {
                vk::ImageTiling::DRM_FORMAT_MODIFIER_EXT
            } else {
                vk::ImageTiling::LINEAR
            })
            .usage(vk::ImageUsageFlags::SAMPLED)
            .sharing_mode(vk::SharingMode::EXCLUSIVE)
            .initial_layout(vk::ImageLayout::UNDEFINED);

        if use_modifier {
            img_info = img_info.push_next(&mut drm_mod);
        }

        let src_image = unsafe { dev.create_image(&img_info, None) }
            .map_err(|e| format!("create DMA-BUF VkImage: {e:?}"))?;

        let result = self.import_and_draw_dmabuf(src_image, src_format, frame);

        unsafe {
            dev.destroy_image(src_image, None);
        }
        result
    }

    /// Copy the current straight-alpha RGBA8 canvas image into a CPU slice
    /// (`width * height * 4` bytes). Used when the plugin requested CPU SHM
    /// fallback (e.g. legacy Nouveau GLX UUID mismatch or missing
    /// `GL_EXT_memory_object_fd`) while CEF is still delivering DMA-BUFs.
    pub fn readback_canvas_into(&self, dst_rgba: &mut [u8]) -> Result<(), String> {
        let byte_len = (self.inner.width as usize) * (self.inner.height as usize) * 4;
        if dst_rgba.len() < byte_len {
            return Err(format!(
                "readback slice too small: {} < {byte_len}",
                dst_rgba.len()
            ));
        }

        let dev = &self.inner.device;
        let mut rb_guard = self
            .inner
            .readback
            .lock()
            .map_err(|_| "readback mutex poisoned".to_string())?;

        if rb_guard.is_none() {
            let buffer = unsafe {
                dev.create_buffer(
                    &vk::BufferCreateInfo::default()
                        .size(byte_len as u64)
                        .usage(vk::BufferUsageFlags::TRANSFER_DST)
                        .sharing_mode(vk::SharingMode::EXCLUSIVE),
                    None,
                )
            }
            .map_err(|e| format!("readback create_buffer: {e:?}"))?;
            let reqs = unsafe { dev.get_buffer_memory_requirements(buffer) };
            let mem_type = find_memory_type(
                &self.inner.mem_props,
                reqs.memory_type_bits,
                vk::MemoryPropertyFlags::HOST_VISIBLE | vk::MemoryPropertyFlags::HOST_COHERENT,
            )
            .ok_or_else(|| {
                unsafe { dev.destroy_buffer(buffer, None) };
                "readback: no host-visible memory type".to_string()
            })?;
            let memory = unsafe {
                dev.allocate_memory(
                    &vk::MemoryAllocateInfo::default()
                        .allocation_size(reqs.size)
                        .memory_type_index(mem_type),
                    None,
                )
            }
            .map_err(|e| {
                unsafe { dev.destroy_buffer(buffer, None) };
                format!("readback allocate_memory: {e:?}")
            })?;
            unsafe { dev.bind_buffer_memory(buffer, memory, 0) }.map_err(|e| {
                unsafe {
                    dev.destroy_buffer(buffer, None);
                    dev.free_memory(memory, None);
                }
                format!("readback bind_buffer_memory: {e:?}")
            })?;
            let ptr = unsafe {
                dev.map_memory(memory, 0, byte_len as u64, vk::MemoryMapFlags::empty())
            }
            .map_err(|e| {
                unsafe {
                    dev.destroy_buffer(buffer, None);
                    dev.free_memory(memory, None);
                }
                format!("readback map_memory: {e:?}")
            })? as *const u8;

            *rb_guard = Some(ReadbackStaging {
                buffer,
                memory,
                ptr,
                size: byte_len,
            });
        }

        let rb = rb_guard.as_ref().unwrap();
        let cb = self.inner.cmd_buf;
        unsafe {
            dev.reset_command_buffer(cb, vk::CommandBufferResetFlags::empty())
                .map_err(|e| format!("readback reset cmd buf: {e:?}"))?;
            dev.begin_command_buffer(
                cb,
                &vk::CommandBufferBeginInfo::default()
                    .flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT),
            )
            .map_err(|e| format!("readback begin cmd buf: {e:?}"))?;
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
                image_offset: vk::Offset3D { x: 0, y: 0, z: 0 },
                image_extent: vk::Extent3D {
                    width: self.inner.width,
                    height: self.inner.height,
                    depth: 1,
                },
            };
            dev.cmd_copy_image_to_buffer(
                cb,
                self.inner.canvas_image,
                vk::ImageLayout::GENERAL,
                rb.buffer,
                &[region],
            );
            dev.end_command_buffer(cb)
                .map_err(|e| format!("readback end cmd buf: {e:?}"))?;
            dev.reset_fences(&[self.inner.fence])
                .map_err(|e| format!("readback reset fence: {e:?}"))?;
            let submit = vk::SubmitInfo::default().command_buffers(std::slice::from_ref(&cb));
            dev.queue_submit(self.inner.queue, &[submit], self.inner.fence)
                .map_err(|e| format!("readback submit: {e:?}"))?;
            dev.wait_for_fences(&[self.inner.fence], true, 5_000_000_000)
                .map_err(|e| format!("readback wait fence: {e:?}"))?;

            std::ptr::copy_nonoverlapping(rb.ptr, dst_rgba.as_mut_ptr(), rb.size);
        }
        Ok(())
    }

    fn import_and_draw_dmabuf(
        &self,
        src_image: vk::Image,
        src_format: vk::Format,
        frame: &DmaBufFrame<'_>,
    ) -> Result<(), String> {
        let dev = &self.inner.device;
        let reqs = unsafe { dev.get_image_memory_requirements(src_image) };

        let duped = dup_fd(frame.planes[0].fd)
            .map_err(|e| format!("dup DMA-BUF fd {} failed: {e}", frame.planes[0].fd))?;

        let mem_type = find_memory_type(
            &self.inner.mem_props,
            reqs.memory_type_bits,
            vk::MemoryPropertyFlags::empty(),
        )
        .ok_or_else(|| "no compatible memory type for DMA-BUF import".to_string())?;

        let raw_fd = duped.into_raw_fd();
        let mut import_fd = vk::ImportMemoryFdInfoKHR::default()
            .handle_type(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT)
            .fd(raw_fd);
        let mut dedicated = vk::MemoryDedicatedAllocateInfo::default().image(src_image);
        let alloc_info = vk::MemoryAllocateInfo::default()
            .push_next(&mut import_fd)
            .push_next(&mut dedicated)
            .allocation_size(reqs.size)
            .memory_type_index(mem_type);

        let src_mem = match unsafe { dev.allocate_memory(&alloc_info, None) } {
            Ok(m) => m,
            Err(e) => {
                // On error, Vulkan did NOT take ownership of `raw_fd` — close it.
                unsafe { libc::close(raw_fd) };
                return Err(format!("vkAllocateMemory(DMA_BUF_EXT) failed: {e:?}"));
            }
        };

        let draw_res = (|| -> Result<(), String> {
            unsafe { dev.bind_image_memory(src_image, src_mem, 0) }
                .map_err(|e| format!("bind DMA-BUF memory: {e:?}"))?;

            let view_info = vk::ImageViewCreateInfo::default()
                .image(src_image)
                .view_type(vk::ImageViewType::TYPE_2D)
                .format(src_format)
                .subresource_range(vk::ImageSubresourceRange {
                    aspect_mask: vk::ImageAspectFlags::COLOR,
                    base_mip_level: 0,
                    level_count: 1,
                    base_array_layer: 0,
                    layer_count: 1,
                });
            let src_view = unsafe { dev.create_image_view(&view_info, None) }
                .map_err(|e| format!("create DMA-BUF image view: {e:?}"))?;

            let r = self.run_unpremul_pass(src_image, src_view, frame.width, frame.height);
            unsafe { dev.destroy_image_view(src_view, None) };
            r
        })();

        unsafe {
            dev.free_memory(src_mem, None);
        }
        draw_res
    }

    /// Run the fullscreen-triangle unpremul pass from `src_image` / `src_view`
    /// into our persistent RGBA8 canvas image and wait for GPU completion.
    fn run_unpremul_pass(
        &self,
        src_image: vk::Image,
        src_view: vk::ImageView,
        src_w: u32,
        src_h: u32,
    ) -> Result<(), String> {
        let dev = &self.inner.device;

        let img_desc = vk::DescriptorImageInfo::default()
            .image_view(src_view)
            .image_layout(vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL);
        let write = vk::WriteDescriptorSet::default()
            .dst_set(self.inner.desc_set)
            .dst_binding(0)
            .descriptor_type(vk::DescriptorType::SAMPLED_IMAGE)
            .image_info(std::slice::from_ref(&img_desc));
        unsafe { dev.update_descriptor_sets(&[write], &[]) };

        let cb = self.inner.cmd_buf;
        unsafe {
            dev.reset_command_buffer(cb, vk::CommandBufferResetFlags::empty())
                .map_err(|e| format!("reset cmd buf: {e:?}"))?;
            dev.begin_command_buffer(
                cb,
                &vk::CommandBufferBeginInfo::default()
                    .flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT),
            )
            .map_err(|e| format!("begin cmd buf: {e:?}"))?;

            // Transition imported source from GENERAL -> SHADER_READ_ONLY_OPTIMAL.
            // Using GENERAL (never UNDEFINED) preserves externally written pixels.
            let src_barrier = vk::ImageMemoryBarrier::default()
                .src_access_mask(vk::AccessFlags::MEMORY_WRITE)
                .dst_access_mask(vk::AccessFlags::SHADER_READ)
                .old_layout(vk::ImageLayout::GENERAL)
                .new_layout(vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL)
                .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                .image(src_image)
                .subresource_range(vk::ImageSubresourceRange {
                    aspect_mask: vk::ImageAspectFlags::COLOR,
                    base_mip_level: 0,
                    level_count: 1,
                    base_array_layer: 0,
                    layer_count: 1,
                });
            dev.cmd_pipeline_barrier(
                cb,
                vk::PipelineStageFlags::TOP_OF_PIPE,
                vk::PipelineStageFlags::FRAGMENT_SHADER,
                vk::DependencyFlags::empty(),
                &[],
                &[],
                &[src_barrier],
            );

            let clear_val = vk::ClearValue {
                color: vk::ClearColorValue {
                    float32: [0.0, 0.0, 0.0, 0.0],
                },
            };
            let rp_begin = vk::RenderPassBeginInfo::default()
                .render_pass(self.inner.render_pass)
                .framebuffer(self.inner.canvas_fb)
                .render_area(vk::Rect2D {
                    offset: vk::Offset2D { x: 0, y: 0 },
                    extent: vk::Extent2D {
                        width: self.inner.width,
                        height: self.inner.height,
                    },
                })
                .clear_values(std::slice::from_ref(&clear_val));

            dev.cmd_begin_render_pass(cb, &rp_begin, vk::SubpassContents::INLINE);
            dev.cmd_bind_pipeline(cb, vk::PipelineBindPoint::GRAPHICS, self.inner.pipeline);
            dev.cmd_bind_descriptor_sets(
                cb,
                vk::PipelineBindPoint::GRAPHICS,
                self.inner.pipeline_layout,
                0,
                &[self.inner.desc_set],
                &[],
            );

            // Clamp viewport + scissor to min(src, canvas) so stale pre-resize
            // CEF frames never sample out-of-bounds.
            let draw_w = src_w.min(self.inner.width);
            let draw_h = src_h.min(self.inner.height);
            let viewport = vk::Viewport {
                x: 0.0,
                y: 0.0,
                width: draw_w as f32,
                height: draw_h as f32,
                min_depth: 0.0,
                max_depth: 1.0,
            };
            let scissor = vk::Rect2D {
                offset: vk::Offset2D { x: 0, y: 0 },
                extent: vk::Extent2D {
                    width: draw_w,
                    height: draw_h,
                },
            };
            dev.cmd_set_viewport(cb, 0, &[viewport]);
            dev.cmd_set_scissor(cb, 0, &[scissor]);
            dev.cmd_draw(cb, 3, 1, 0, 0);
            dev.cmd_end_render_pass(cb);

            dev.end_command_buffer(cb)
                .map_err(|e| format!("end cmd buf: {e:?}"))?;

            dev.reset_fences(&[self.inner.fence])
                .map_err(|e| format!("reset fence: {e:?}"))?;
            let submit = vk::SubmitInfo::default().command_buffers(std::slice::from_ref(&cb));
            dev.queue_submit(self.inner.queue, &[submit], self.inner.fence)
                .map_err(|e| format!("queue submit: {e:?}"))?;
            dev.wait_for_fences(&[self.inner.fence], true, 5_000_000_000)
                .map_err(|e| format!("wait fence: {e:?}"))?;
        }

        Ok(())
    }
}

fn find_memory_type(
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

fn next_canvas_id() -> u32 {
    static COUNTER: AtomicU32 = AtomicU32::new(0);
    let seq = COUNTER.fetch_add(1, Ordering::Relaxed).wrapping_add(1);
    let pid = std::process::id();
    let mixed = pid.wrapping_mul(0x9E37_79B1) ^ seq.wrapping_mul(0x85EB_CA6B);
    if mixed == 0 {
        1
    } else {
        mixed
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// End-to-end test of the Vulkan un-premultiply + BGRA→RGBA swizzle pass
    /// and OPAQUE_FD canvas export on whatever Vulkan device is available here
    /// (NVK or llvmpipe).
    #[test]
    fn unpremul_pass_swizzles_and_unpremultiplies_bgra_to_rgba() {
        let bridge = VulkanBridge::create(16, 16, None).expect("VulkanBridge::create");
        let dev = &bridge.inner.device;

        // Create a linear host-visible BGRA8 source image to simulate CEF's
        // premultiplied BGRA8 output (same layout as CEF's DMA-BUF).
        let src_info = vk::ImageCreateInfo::default()
            .image_type(vk::ImageType::TYPE_2D)
            .format(vk::Format::B8G8R8A8_UNORM)
            .extent(vk::Extent3D {
                width: 16,
                height: 16,
                depth: 1,
            })
            .mip_levels(1)
            .array_layers(1)
            .samples(vk::SampleCountFlags::TYPE_1)
            .tiling(vk::ImageTiling::LINEAR)
            .usage(vk::ImageUsageFlags::SAMPLED)
            .sharing_mode(vk::SharingMode::EXCLUSIVE)
            .initial_layout(vk::ImageLayout::PREINITIALIZED);
        let src_img = unsafe { dev.create_image(&src_info, None) }.unwrap();
        let reqs = unsafe { dev.get_image_memory_requirements(src_img) };
        let mem_type = find_memory_type(
            &bridge.inner.mem_props,
            reqs.memory_type_bits,
            vk::MemoryPropertyFlags::HOST_VISIBLE | vk::MemoryPropertyFlags::HOST_COHERENT,
        )
        .unwrap();
        let src_mem = unsafe {
            dev.allocate_memory(
                &vk::MemoryAllocateInfo::default()
                    .allocation_size(reqs.size)
                    .memory_type_index(mem_type),
                None,
            )
        }
        .unwrap();
        unsafe { dev.bind_image_memory(src_img, src_mem, 0) }.unwrap();

        let sub_layout = unsafe {
            dev.get_image_subresource_layout(
                src_img,
                vk::ImageSubresource {
                    aspect_mask: vk::ImageAspectFlags::COLOR,
                    mip_level: 0,
                    array_layer: 0,
                },
            )
        };

        // Write two test pixels:
        //   (0, 0) row 0: opaque encoding pixel R=0xDD, G=0x03, B=0x11, A=0xFF
        //                 in BGRA memory: [0x11, 0x03, 0xDD, 0xFF]
        //   (2, 3):       premul red rgba(255,0,0,0.5) -> BGRA [0x00, 0x00, 0x80, 0x80]
        //   (5, 5):       fully transparent [0x00, 0x00, 0x00, 0x00]
        unsafe {
            let ptr = dev
                .map_memory(src_mem, 0, reqs.size, vk::MemoryMapFlags::empty())
                .unwrap() as *mut u8;
            std::ptr::write_bytes(ptr, 0, reqs.size as usize);
            let pitch = sub_layout.row_pitch as usize;
            let p0 = ptr.add(sub_layout.offset as usize);
            *p0.add(0) = 0x11;
            *p0.add(1) = 0x03;
            *p0.add(2) = 0xDD;
            *p0.add(3) = 0xFF;

            let p1 = ptr.add(sub_layout.offset as usize + 3 * pitch + 2 * 4);
            *p1.add(0) = 0x00;
            *p1.add(1) = 0x00;
            *p1.add(2) = 0x80;
            *p1.add(3) = 0x80;

            dev.unmap_memory(src_mem);
        }

        let src_view = unsafe {
            dev.create_image_view(
                &vk::ImageViewCreateInfo::default()
                    .image(src_img)
                    .view_type(vk::ImageViewType::TYPE_2D)
                    .format(vk::Format::B8G8R8A8_UNORM)
                    .subresource_range(vk::ImageSubresourceRange {
                        aspect_mask: vk::ImageAspectFlags::COLOR,
                        base_mip_level: 0,
                        level_count: 1,
                        base_array_layer: 0,
                        layer_count: 1,
                    }),
                None,
            )
        }
        .unwrap();

        bridge
            .run_unpremul_pass(src_img, src_view, 16, 16)
            .expect("run_unpremul_pass");

        // Read back the canvas image into a host-visible staging buffer.
        let buf_size = (16 * 16 * 4) as u64;
        let staging_buf = unsafe {
            dev.create_buffer(
                &vk::BufferCreateInfo::default()
                    .size(buf_size)
                    .usage(vk::BufferUsageFlags::TRANSFER_DST)
                    .sharing_mode(vk::SharingMode::EXCLUSIVE),
                None,
            )
        }
        .unwrap();
        let buf_reqs = unsafe { dev.get_buffer_memory_requirements(staging_buf) };
        let buf_mem_type = find_memory_type(
            &bridge.inner.mem_props,
            buf_reqs.memory_type_bits,
            vk::MemoryPropertyFlags::HOST_VISIBLE | vk::MemoryPropertyFlags::HOST_COHERENT,
        )
        .unwrap();
        let staging_mem = unsafe {
            dev.allocate_memory(
                &vk::MemoryAllocateInfo::default()
                    .allocation_size(buf_reqs.size)
                    .memory_type_index(buf_mem_type),
                None,
            )
        }
        .unwrap();
        unsafe { dev.bind_buffer_memory(staging_buf, staging_mem, 0) }.unwrap();

        let cb = bridge.inner.cmd_buf;
        unsafe {
            dev.reset_command_buffer(cb, vk::CommandBufferResetFlags::empty())
                .unwrap();
            dev.begin_command_buffer(
                cb,
                &vk::CommandBufferBeginInfo::default()
                    .flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT),
            )
            .unwrap();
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
                image_offset: vk::Offset3D { x: 0, y: 0, z: 0 },
                image_extent: vk::Extent3D {
                    width: 16,
                    height: 16,
                    depth: 1,
                },
            };
            dev.cmd_copy_image_to_buffer(
                cb,
                bridge.inner.canvas_image,
                vk::ImageLayout::GENERAL,
                staging_buf,
                &[region],
            );
            dev.end_command_buffer(cb).unwrap();
            dev.reset_fences(&[bridge.inner.fence]).unwrap();
            let submit = vk::SubmitInfo::default().command_buffers(std::slice::from_ref(&cb));
            dev.queue_submit(bridge.inner.queue, &[submit], bridge.inner.fence)
                .unwrap();
            dev.wait_for_fences(&[bridge.inner.fence], true, 5_000_000_000)
                .unwrap();

            let out = std::slice::from_raw_parts(
                dev.map_memory(staging_mem, 0, buf_size, vk::MemoryMapFlags::empty())
                    .unwrap() as *const u8,
                buf_size as usize,
            );
            // (0, 0): RGBA should be [0xDD, 0x03, 0x11, 0xFF]
            assert_eq!(&out[0..4], &[0xDD, 0x03, 0x11, 0xFF]);
            // (2, 3): un-premultiplied red RGBA should be [0xFF, 0x00, 0x00, 0x80]
            let off1 = (3 * 16 + 2) * 4;
            assert_eq!(&out[off1..off1 + 4], &[0xFF, 0x00, 0x00, 0x80]);
            // (5, 5): transparent black
            let off2 = (5 * 16 + 5) * 4;
            assert_eq!(&out[off2..off2 + 4], &[0x00, 0x00, 0x00, 0x00]);
            dev.unmap_memory(staging_mem);

            dev.destroy_buffer(staging_buf, None);
            dev.free_memory(staging_mem, None);
            dev.destroy_image_view(src_view, None);
            dev.destroy_image(src_img, None);
            dev.free_memory(src_mem, None);
        }

        // Also verify OPAQUE_FD export succeeds and returns a valid FD.
        let fd = bridge.export_canvas_fd().expect("export_canvas_fd");
        use std::os::fd::AsRawFd;
        assert!(unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_GETFD) } != -1);
    }
}
