//! Draws the performance monitor's pictures over the image that is about to be presented: Vulkan's
//! part of `latch_hook::monitor`. A layer has no queue of its own, so the hook's thread writes the
//! pixels straight into memory that the shader reads, in video memory where the driver allows it.

use std::ffi::c_void;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::ops::Deref;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Once};

use ash::{vk, vk::Handle};
use latch_hook::monitor::{self, Coding, Painter, Render, Stage};
use latch_hook::qpc_100ns;
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_R16G16B16A16_FLOAT;

use crate::capture::SetDeviceLoaderData;
use crate::{DeviceData, lock};

static STAGE: Stage<Vulkan> = Stage::new();
/// Out of use, also for the GPU. Freeing one takes 1.5 to 2 ms, too long for the thread that presents,
/// so this waits until a pipeline is built again or its device goes.
static DISCARDED: Mutex<Vec<Objects>> = Mutex::new(Vec::new());

/// More than a game can have in flight, so that a busy one (a frame without the picture) is rare.
const FRAMES: usize = 8;
const GPU_WAIT_NS: u64 = 500_000_000;
const MAX_WAITS: usize = 16;

const NOT_DRAWABLE: u32 = 0xE000_0015;
const NO_GRAPHICS_QUEUE: u32 = 0xE000_0017;
const EXCLUDED: u32 = 0xE000_0018;
const NO_MEMORY: u32 = 0xE000_0019;
const BROKEN: u32 = 0xE000_0012;

/// A swapchain of the game, as created.
pub struct Swapchain {
    images: Vec<vk::Image>,
    pub extent: vk::Extent2D,
    format: vk::Format,
    color_space: vk::ColorSpaceKHR,
    /// Its images can be rendered to.
    drawable: bool,
    /// By image, made when first needed.
    drawables: Mutex<Vec<Drawable>>,
}

#[derive(Clone, Default)]
struct Drawable {
    view: vk::ImageView,
    /// Fits the render pass of every pipeline for this format.
    framebuffer: vk::Framebuffer,
    /// Free again when the game presents the same image again; nothing else tells when a present has
    /// finished waiting.
    signal: vk::Semaphore,
}

impl Swapchain {
    pub unsafe fn new(
        data: &DeviceData,
        swapchain: vk::SwapchainKHR,
        info: &vk::SwapchainCreateInfoKHR<'_>,
        drawable: bool,
    ) -> Self {
        let mut images = Vec::new();
        if let Some(get) = data.swapchain.get_images.filter(|_| drawable) {
            let device = data.dispatch.handle();
            let mut count = 0;
            if get(device, swapchain, &mut count, std::ptr::null_mut()) == vk::Result::SUCCESS {
                images.resize(count as usize, vk::Image::null());
                if get(device, swapchain, &mut count, images.as_mut_ptr()) != vk::Result::SUCCESS {
                    images.clear();
                }
            }
        }
        Self {
            drawable: !images.is_empty(),
            drawables: Mutex::new(vec![Drawable::default(); images.len()]),
            images,
            extent: info.image_extent,
            format: info.image_format,
            color_space: info.image_color_space,
        }
    }

    /// What drawing on one image needs.
    unsafe fn drawable(
        &self,
        device: &ash::Device,
        pass: vk::RenderPass,
        index: u32,
    ) -> Result<Drawable, u32> {
        let index = index as usize;
        let mut drawables = lock(&self.drawables);
        let (Some(new), Some(image)) = (drawables.get_mut(index), self.images.get(index)) else {
            return Err(BROKEN);
        };
        // What was made before a failure is used or destroyed later.
        if new.signal.is_null() {
            new.signal = device
                .create_semaphore(&vk::SemaphoreCreateInfo::default(), None)
                .map_err(code)?;
        }
        if new.view.is_null() {
            let info = vk::ImageViewCreateInfo::default()
                .image(*image)
                .view_type(vk::ImageViewType::TYPE_2D)
                .format(self.format)
                .subresource_range(vk::ImageSubresourceRange {
                    aspect_mask: vk::ImageAspectFlags::COLOR,
                    base_mip_level: 0,
                    level_count: 1,
                    base_array_layer: 0,
                    layer_count: 1,
                });
            new.view = device.create_image_view(&info, None).map_err(code)?;
        }
        if new.framebuffer.is_null() {
            let views = [new.view];
            let info = vk::FramebufferCreateInfo::default()
                .render_pass(pass)
                .attachments(&views)
                .width(self.extent.width)
                .height(self.extent.height)
                .layers(1);
            new.framebuffer = device.create_framebuffer(&info, None).map_err(code)?;
        }
        Ok(new.clone())
    }

    /// The game knows that its own work on the images is done; ours may not be.
    pub unsafe fn before_destroy(&self, device: &ash::Device) {
        let mut drawables = lock(&self.drawables);
        if drawables.iter().all(|image| image.view.is_null()) {
            return;
        }
        STAGE.each(|picture| {
            let pipeline = &picture.pipeline;
            if pipeline.device.handle() != device.handle() {
                return;
            }
            let fences: Vec<_> = lock(&pipeline.frames)
                .iter()
                .filter(|frame| frame.busy(device))
                .map(|frame| frame.fence)
                .collect();
            if !fences.is_empty() {
                let _ = device.wait_for_fences(&fences, true, GPU_WAIT_NS);
            }
        });
        for image in drawables.iter_mut() {
            device.destroy_framebuffer(std::mem::take(&mut image.framebuffer), None);
            device.destroy_image_view(std::mem::take(&mut image.view), None);
        }
    }

    /// Presents of the swapchain waited on these.
    pub unsafe fn after_destroy(&self, device: &ash::Device) {
        for image in lock(&self.drawables).drain(..) {
            device.destroy_semaphore(image.signal, None);
        }
    }
}

pub struct Vulkan;

pub struct Target {
    device: ash::Device,
    memory: vk::PhysicalDeviceMemoryProperties,
    set_loader_data: Option<SetDeviceLoaderData>,
    family: u32,
    format: vk::Format,
    color_space: vk::ColorSpaceKHR,
}

/// Dropped only when the GPU is done with it, on any thread.
pub struct Pipeline {
    /// Taken only by `drop`.
    objects: Option<Objects>,
}

impl Deref for Pipeline {
    type Target = Objects;

    fn deref(&self) -> &Objects {
        self.objects.as_ref().expect("taken only by drop")
    }
}

impl Drop for Pipeline {
    fn drop(&mut self) {
        // Otherwise they are freed here.
        if let Ok(mut discarded) = DISCARDED.try_lock() {
            discarded.extend(self.objects.take());
        }
    }
}

pub struct Objects {
    device: ash::Device,
    memory: vk::PhysicalDeviceMemoryProperties,
    white: f32,
    pass: vk::RenderPass,
    binding: vk::DescriptorSetLayout,
    layout: vk::PipelineLayout,
    pipeline: vk::Pipeline,
    pool: vk::CommandPool,
    /// Of the last frame drawn.
    uses: AtomicU64,
    frames: Mutex<Vec<Frame>>,
    spare: Spare,
}

struct Frame {
    command: vk::CommandBuffer,
    fence: vk::Fence,
    /// 0 = never.
    used: u64,
}

impl Frame {
    fn busy(&self, device: &ash::Device) -> bool {
        self.used != 0 && matches!(unsafe { device.get_fence_status(self.fence) }, Ok(false))
    }
}

#[derive(Clone)]
pub struct Pixels(Arc<Lent>);

/// Goes back to the pipeline when no picture uses it, which is after the GPU.
struct Lent {
    /// Taken only by `drop`.
    buffer: Option<Buffer>,
    spare: Spare,
}

/// Allocating and freeing video memory can stall the thread that presents for a millisecond, on
/// whichever thread it is done.
type Spare = Arc<Mutex<Vec<Buffer>>>;

impl Drop for Lent {
    fn drop(&mut self) {
        lock(&self.spare).extend(self.buffer.take());
    }
}

impl PartialEq for Pixels {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

pub struct Buffer {
    device: ash::Device,
    buffer: vk::Buffer,
    memory: vk::DeviceMemory,
    size: usize,
    /// Mapped as long as the memory exists.
    place: *mut u8,
    pool: vk::DescriptorPool,
    set: vk::DescriptorSet,
}

// `place` is written only while the buffer is taken out of `spare`.
unsafe impl Send for Buffer {}

impl Drop for Buffer {
    fn drop(&mut self) {
        unsafe {
            self.device.destroy_descriptor_pool(self.pool, None);
            self.device.destroy_buffer(self.buffer, None);
            self.device.free_memory(self.memory, None);
        }
    }
}

impl Drop for Objects {
    fn drop(&mut self) {
        unsafe {
            for frame in lock(&self.frames).iter() {
                self.device.destroy_fence(frame.fence, None);
            }
            self.device.destroy_command_pool(self.pool, None);
            self.device.destroy_pipeline(self.pipeline, None);
            self.device.destroy_pipeline_layout(self.layout, None);
            self.device
                .destroy_descriptor_set_layout(self.binding, None);
            self.device.destroy_render_pass(self.pass, None);
        }
    }
}

impl Painter for Vulkan {
    type Target = Target;
    type Pipeline = Pipeline;
    type Image = Pixels;

    fn coding(target: &Target, white_nits: u32, _hdr10: bool) -> Option<Coding> {
        coding(target.format, target.color_space, white_nits)
    }

    unsafe fn build(target: &Target, coding: Coding) -> Result<Pipeline, u32> {
        // Anti-cheat may have been loaded since the swapchain was created.
        if !crate::check_policy() {
            return Err(EXCLUDED);
        }
        lock(&DISCARDED).clear();
        let objects = build(target, coding).map_err(code)?;
        Ok(Pipeline {
            objects: Some(objects),
        })
    }

    unsafe fn upload(
        pipeline: &Pipeline,
        _width: u32,
        _height: u32,
        pixels: &[u8],
    ) -> Result<Pixels, u32> {
        let mut spare = lock(&pipeline.spare);
        let fitting = (0..spare.len())
            .filter(|index| spare[*index].size >= pixels.len())
            .min_by_key(|index| spare[*index].size);
        let buffer = match fitting {
            Some(index) => spare.swap_remove(index),
            None => {
                let small = std::mem::take(&mut *spare);
                drop(spare);
                drop(small);
                // A picture that grows a little fits again.
                allocate(pipeline, pixels.len().next_multiple_of(1 << 18))?
            }
        };
        std::ptr::copy_nonoverlapping(pixels.as_ptr(), buffer.place, pixels.len());
        Ok(Pixels(Arc::new(Lent {
            buffer: Some(buffer),
            spare: pipeline.spare.clone(),
        })))
    }

    fn idle(pipeline: &Pipeline, last_use: u64) -> bool {
        !lock(&pipeline.frames)
            .iter()
            .any(|frame| frame.used <= last_use && frame.busy(&pipeline.device))
    }
}

fn code(error: vk::Result) -> u32 {
    error.as_raw() as u32
}

/// Vulkan tells what the numbers mean. A view of an sRGB image with another format would need a flag
/// of the swapchain, so there the blending is in linear light, as for scRGB.
fn coding(format: vk::Format, space: vk::ColorSpaceKHR, white_nits: u32) -> Option<Coding> {
    match (format, space) {
        (
            vk::Format::B8G8R8A8_SRGB
            | vk::Format::R8G8B8A8_SRGB
            | vk::Format::A8B8G8R8_SRGB_PACK32,
            vk::ColorSpaceKHR::SRGB_NONLINEAR,
        ) => Coding::new(DXGI_FORMAT_R16G16B16A16_FLOAT, 0, false),
        (vk::Format::R16G16B16A16_SFLOAT, vk::ColorSpaceKHR::EXTENDED_SRGB_LINEAR_EXT) => {
            Coding::new(DXGI_FORMAT_R16G16B16A16_FLOAT, white_nits, false)
        }
        (_, vk::ColorSpaceKHR::HDR10_ST2084_EXT) => Some(Coding::hdr10(white_nits)),
        (_, vk::ColorSpaceKHR::SRGB_NONLINEAR) => Some(Coding::Srgb),
        _ => None,
    }
}

unsafe fn build(target: &Target, coding: Coding) -> Result<Objects, vk::Result> {
    let device = &target.device;
    let (entry, white) = match coding {
        Coding::Srgb => (c"ps", 0),
        Coding::Scrgb(white) => (c"ps_scrgb", white),
        Coding::Hdr10(white) => (c"ps_hdr10", white),
    };
    // Filled step by step, so that a failure frees what is there.
    let mut new = Objects {
        device: device.clone(),
        memory: target.memory,
        white: white as f32,
        pass: vk::RenderPass::null(),
        binding: vk::DescriptorSetLayout::null(),
        layout: vk::PipelineLayout::null(),
        pipeline: vk::Pipeline::null(),
        pool: vk::CommandPool::null(),
        uses: AtomicU64::new(0),
        frames: Mutex::new(Vec::with_capacity(FRAMES)),
        spare: Spare::default(),
    };
    let attachments = [vk::AttachmentDescription::default()
        .format(target.format)
        .samples(vk::SampleCountFlags::TYPE_1)
        .load_op(vk::AttachmentLoadOp::LOAD)
        .store_op(vk::AttachmentStoreOp::STORE)
        .stencil_load_op(vk::AttachmentLoadOp::DONT_CARE)
        .stencil_store_op(vk::AttachmentStoreOp::DONT_CARE)
        .initial_layout(vk::ImageLayout::PRESENT_SRC_KHR)
        .final_layout(vk::ImageLayout::PRESENT_SRC_KHR)];
    let color = [vk::AttachmentReference {
        attachment: 0,
        layout: vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL,
    }];
    let subpasses = [vk::SubpassDescription::default()
        .pipeline_bind_point(vk::PipelineBindPoint::GRAPHICS)
        .color_attachments(&color)];
    // Before: whatever the game or the capture did last. After: the semaphore covers the present.
    let dependencies = [
        vk::SubpassDependency {
            src_subpass: vk::SUBPASS_EXTERNAL,
            dst_subpass: 0,
            src_stage_mask: vk::PipelineStageFlags::ALL_COMMANDS,
            dst_stage_mask: vk::PipelineStageFlags::COLOR_ATTACHMENT_OUTPUT,
            src_access_mask: vk::AccessFlags::MEMORY_WRITE,
            dst_access_mask: vk::AccessFlags::COLOR_ATTACHMENT_READ
                | vk::AccessFlags::COLOR_ATTACHMENT_WRITE,
            ..Default::default()
        },
        vk::SubpassDependency {
            src_subpass: 0,
            dst_subpass: vk::SUBPASS_EXTERNAL,
            src_stage_mask: vk::PipelineStageFlags::COLOR_ATTACHMENT_OUTPUT,
            dst_stage_mask: vk::PipelineStageFlags::BOTTOM_OF_PIPE,
            src_access_mask: vk::AccessFlags::COLOR_ATTACHMENT_WRITE,
            ..Default::default()
        },
    ];
    new.pass = device.create_render_pass(
        &vk::RenderPassCreateInfo::default()
            .attachments(&attachments)
            .subpasses(&subpasses)
            .dependencies(&dependencies),
        None,
    )?;
    let bindings = [vk::DescriptorSetLayoutBinding::default()
        .binding(0)
        .descriptor_type(vk::DescriptorType::STORAGE_BUFFER)
        .descriptor_count(1)
        .stage_flags(vk::ShaderStageFlags::FRAGMENT)];
    new.binding = device.create_descriptor_set_layout(
        &vk::DescriptorSetLayoutCreateInfo::default().bindings(&bindings),
        None,
    )?;
    let sets = [new.binding];
    let ranges = [vk::PushConstantRange {
        stage_flags: vk::ShaderStageFlags::VERTEX | vk::ShaderStageFlags::FRAGMENT,
        offset: 0,
        size: 12,
    }];
    new.layout = device.create_pipeline_layout(
        &vk::PipelineLayoutCreateInfo::default()
            .set_layouts(&sets)
            .push_constant_ranges(&ranges),
        None,
    )?;
    let words: Vec<u32> = include_bytes!("monitor.spv")
        .chunks_exact(4)
        .map(|word| u32::from_le_bytes([word[0], word[1], word[2], word[3]]))
        .collect();
    let shaders =
        device.create_shader_module(&vk::ShaderModuleCreateInfo::default().code(&words), None)?;
    let stage = |stage, name| {
        vk::PipelineShaderStageCreateInfo::default()
            .stage(stage)
            .module(shaders)
            .name(name)
    };
    let stages = [
        stage(vk::ShaderStageFlags::VERTEX, c"vs"),
        stage(vk::ShaderStageFlags::FRAGMENT, entry),
    ];
    let blend = [vk::PipelineColorBlendAttachmentState::default()
        .blend_enable(true)
        .src_color_blend_factor(vk::BlendFactor::ONE)
        .dst_color_blend_factor(vk::BlendFactor::ONE_MINUS_SRC_ALPHA)
        .color_blend_op(vk::BlendOp::ADD)
        .src_alpha_blend_factor(vk::BlendFactor::ZERO)
        .dst_alpha_blend_factor(vk::BlendFactor::ONE)
        .alpha_blend_op(vk::BlendOp::ADD)
        .color_write_mask(
            vk::ColorComponentFlags::R | vk::ColorComponentFlags::G | vk::ColorComponentFlags::B,
        )];
    let dynamic = [vk::DynamicState::VIEWPORT, vk::DynamicState::SCISSOR];
    let created = device.create_graphics_pipelines(
        vk::PipelineCache::null(),
        &[vk::GraphicsPipelineCreateInfo::default()
            .stages(&stages)
            .vertex_input_state(&vk::PipelineVertexInputStateCreateInfo::default())
            .input_assembly_state(
                &vk::PipelineInputAssemblyStateCreateInfo::default()
                    .topology(vk::PrimitiveTopology::TRIANGLE_STRIP),
            )
            .viewport_state(
                &vk::PipelineViewportStateCreateInfo::default()
                    .viewport_count(1)
                    .scissor_count(1),
            )
            .rasterization_state(
                &vk::PipelineRasterizationStateCreateInfo::default()
                    .polygon_mode(vk::PolygonMode::FILL)
                    .cull_mode(vk::CullModeFlags::NONE)
                    .line_width(1.0),
            )
            .multisample_state(
                &vk::PipelineMultisampleStateCreateInfo::default()
                    .rasterization_samples(vk::SampleCountFlags::TYPE_1),
            )
            .color_blend_state(
                &vk::PipelineColorBlendStateCreateInfo::default().attachments(&blend),
            )
            .dynamic_state(&vk::PipelineDynamicStateCreateInfo::default().dynamic_states(&dynamic))
            .layout(new.layout)
            .render_pass(new.pass)],
        None,
    );
    device.destroy_shader_module(shaders, None);
    new.pipeline = created.map_err(|(_, error)| error)?[0];
    new.pool = device.create_command_pool(
        &vk::CommandPoolCreateInfo::default()
            .queue_family_index(target.family)
            .flags(vk::CommandPoolCreateFlags::RESET_COMMAND_BUFFER),
        None,
    )?;
    let commands = device.allocate_command_buffers(
        &vk::CommandBufferAllocateInfo::default()
            .command_pool(new.pool)
            .level(vk::CommandBufferLevel::PRIMARY)
            .command_buffer_count(FRAMES as u32),
    )?;
    for command in commands {
        // See `CommandFrames::new`.
        if let Some(set) = target.set_loader_data {
            set(device.handle(), command.as_raw() as *mut c_void).result()?;
        }
        lock(&new.frames).push(Frame {
            command,
            fence: device.create_fence(&vk::FenceCreateInfo::default(), None)?,
            used: 0,
        });
    }
    Ok(new)
}

unsafe fn allocate(pipeline: &Pipeline, size: usize) -> Result<Buffer, u32> {
    let device = &pipeline.device;
    // Filled step by step, so that a failure frees what is there.
    let mut new = Buffer {
        device: device.clone(),
        buffer: vk::Buffer::null(),
        memory: vk::DeviceMemory::null(),
        size,
        place: std::ptr::null_mut(),
        pool: vk::DescriptorPool::null(),
        set: vk::DescriptorSet::null(),
    };
    new.buffer = device
        .create_buffer(
            &vk::BufferCreateInfo::default()
                .size(size as u64)
                .usage(vk::BufferUsageFlags::STORAGE_BUFFER),
            None,
        )
        .map_err(code)?;
    let needs = device.get_buffer_memory_requirements(new.buffer);
    let written = vk::MemoryPropertyFlags::HOST_VISIBLE | vk::MemoryPropertyFlags::HOST_COHERENT;
    // The part of video memory that the CPU can write may be small and full.
    for flags in [written | vk::MemoryPropertyFlags::DEVICE_LOCAL, written] {
        let kind = pipeline
            .memory
            .memory_types_as_slice()
            .iter()
            .enumerate()
            .position(|(index, kind)| {
                needs.memory_type_bits & (1 << index) != 0 && kind.property_flags.contains(flags)
            });
        if let Some(kind) = kind
            && let Ok(memory) = device.allocate_memory(
                &vk::MemoryAllocateInfo::default()
                    .allocation_size(needs.size)
                    .memory_type_index(kind as u32),
                None,
            )
        {
            new.memory = memory;
            break;
        }
    }
    if new.memory == vk::DeviceMemory::null() {
        return Err(NO_MEMORY);
    }
    device
        .bind_buffer_memory(new.buffer, new.memory, 0)
        .map_err(code)?;
    new.place = device
        .map_memory(new.memory, 0, vk::WHOLE_SIZE, vk::MemoryMapFlags::empty())
        .map_err(code)?
        .cast();

    let sizes = [vk::DescriptorPoolSize {
        ty: vk::DescriptorType::STORAGE_BUFFER,
        descriptor_count: 1,
    }];
    new.pool = device
        .create_descriptor_pool(
            &vk::DescriptorPoolCreateInfo::default()
                .max_sets(1)
                .pool_sizes(&sizes),
            None,
        )
        .map_err(code)?;
    let layouts = [pipeline.binding];
    new.set = device
        .allocate_descriptor_sets(
            &vk::DescriptorSetAllocateInfo::default()
                .descriptor_pool(new.pool)
                .set_layouts(&layouts),
        )
        .map_err(code)?[0];
    let buffers = [vk::DescriptorBufferInfo {
        buffer: new.buffer,
        offset: 0,
        range: vk::WHOLE_SIZE,
    }];
    device.update_descriptor_sets(
        &[vk::WriteDescriptorSet::default()
            .dst_set(new.set)
            .dst_binding(0)
            .descriptor_type(vk::DescriptorType::STORAGE_BUFFER)
            .buffer_info(&buffers)],
        &[],
    );
    Ok(new)
}

/// Starts the thread that uploads the pictures, once in a process that can be drawn on: its event tells
/// the engine so. It sleeps until the monitor's process signals.
pub fn start() {
    static STARTED: Once = Once::new();
    STARTED.call_once(|| {
        if latch_hook::pin_module() {
            let _ = std::thread::Builder::new()
                .name("latch-monitor".into())
                .spawn(|| unsafe { monitor::serve() });
        }
    });
}

/// The game destroys the device: no other thread uses it or its queues any more.
pub fn device_destroyed(device: &ash::Device) {
    monitor::withdraw();
    let mut used = false;
    STAGE.each(|picture| used |= picture.pipeline.device.handle() == device.handle());
    if used {
        unsafe {
            let _ = device.device_wait_idle();
        }
    }
    STAGE.reset();
    // The hook's thread clears it for other devices; the lock makes it finish first.
    lock(&DISCARDED).retain(|objects| objects.device.handle() != device.handle());
}

/// Draws over the image of the main swapchain, `main` in `info`. Returns the semaphore the present
/// must wait on instead of `waits`, or `None` if nothing was drawn.
pub unsafe fn present(
    data: &DeviceData,
    queue: vk::Queue,
    family: u32,
    info: &vk::PresentInfoKHR<'_>,
    main: Option<usize>,
    waits: &[vk::Semaphore],
) -> Option<vk::Semaphore> {
    if !monitor::active() {
        STAGE.release();
        return None;
    }
    let main = main?;
    let start = qpc_100ns();
    let handle = *crate::slice(info.p_swapchains, info.swapchain_count).get(main)?;
    let index = *crate::slice(info.p_image_indices, info.swapchain_count).get(main)?;
    let swapchain = lock(&crate::SWAPCHAINS).get(&handle.as_raw()).cloned()?;
    let mut signal = None;
    STAGE.present(start, |render| {
        signal = draw(render, data, queue, family, &swapchain, index, waits)?;
        Ok(signal.is_some())
    });
    signal
}

unsafe fn draw(
    render: &mut Render<Vulkan>,
    data: &DeviceData,
    queue: vk::Queue,
    family: u32,
    swapchain: &Swapchain,
    index: u32,
    waits: &[vk::Semaphore],
) -> Result<Option<vk::Semaphore>, u32> {
    if !swapchain.drawable {
        return Err(NOT_DRAWABLE);
    }
    let graphics = data
        .queue_families
        .get(family as usize)
        .is_some_and(|family| family.queue_flags.contains(vk::QueueFlags::GRAPHICS));
    if !graphics {
        return Err(NO_GRAPHICS_QUEUE);
    }
    // shortcut: as in `record_and_submit`.
    if waits.len() > MAX_WAITS {
        return Err(BROKEN);
    }
    let device = &data.dispatch;
    let mut hasher = DefaultHasher::new();
    (device.handle(), family, swapchain.color_space).hash(&mut hasher);
    let key = (hasher.finish(), swapchain.format.as_raw() as u32);
    let request = || Target {
        device: device.clone(),
        memory: data
            .instance
            .get_physical_device_memory_properties(data.physical),
        set_loader_data: data.set_loader_data,
        family,
        format: swapchain.format,
        color_space: swapchain.color_space,
    };
    let Some(picture) = render.picture(&STAGE, key, request) else {
        return Ok(None);
    };
    let pipeline = &picture.pipeline;
    let mut frames = lock(&pipeline.frames);
    let used = pipeline.uses.load(Ordering::Relaxed) + 1;
    let frame = &mut frames[used as usize % FRAMES];
    if frame.busy(device) {
        return Ok(None);
    }
    let image = swapchain.drawable(device, pipeline.pass, index)?;
    let command = frame.command;
    device
        .begin_command_buffer(
            command,
            &vk::CommandBufferBeginInfo::default()
                .flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT),
        )
        .map_err(code)?;
    let whole = vk::Rect2D {
        offset: vk::Offset2D::default(),
        extent: swapchain.extent,
    };
    device.cmd_begin_render_pass(
        command,
        &vk::RenderPassBeginInfo::default()
            .render_pass(pipeline.pass)
            .framebuffer(image.framebuffer)
            .render_area(whole),
        vk::SubpassContents::INLINE,
    );
    device.cmd_bind_pipeline(command, vk::PipelineBindPoint::GRAPHICS, pipeline.pipeline);
    device.cmd_set_scissor(command, 0, &[whole]);
    for image in picture.images.iter().flatten() {
        let Some(buffer) = &image.image.0.buffer else {
            continue;
        };
        device.cmd_set_viewport(
            command,
            0,
            &[vk::Viewport {
                x: image.x as f32,
                y: image.y as f32,
                width: image.width as f32,
                height: image.height as f32,
                min_depth: 0.0,
                max_depth: 1.0,
            }],
        );
        device.cmd_bind_descriptor_sets(
            command,
            vk::PipelineBindPoint::GRAPHICS,
            pipeline.layout,
            0,
            &[buffer.set],
            &[],
        );
        let mut constants = [0; 12];
        for (place, value) in
            constants
                .chunks_exact_mut(4)
                .zip([pipeline.white.to_bits(), image.width, image.height])
        {
            place.copy_from_slice(&value.to_le_bytes());
        }
        device.cmd_push_constants(
            command,
            pipeline.layout,
            vk::ShaderStageFlags::VERTEX | vk::ShaderStageFlags::FRAGMENT,
            0,
            &constants,
        );
        device.cmd_draw(command, 4, 1, 0, 0);
    }
    device.cmd_end_render_pass(command);
    device.end_command_buffer(command).map_err(code)?;
    let stages = [vk::PipelineStageFlags::COLOR_ATTACHMENT_OUTPUT; MAX_WAITS];
    let commands = [command];
    let signals = [image.signal];
    let submit = vk::SubmitInfo::default()
        .wait_semaphores(waits)
        .wait_dst_stage_mask(&stages[..waits.len()])
        .command_buffers(&commands)
        .signal_semaphores(&signals);
    // A frame whose submission failed has no work that could end its fence.
    frame.used = 0;
    device.reset_fences(&[frame.fence]).map_err(code)?;
    device
        .queue_submit(queue, &[submit], frame.fence)
        .map_err(code)?;
    frame.used = used;
    pipeline.uses.store(used, Ordering::Relaxed);
    drop(frames);
    picture.last_use = used;
    Ok(Some(image.signal))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn coding_of_swapchains() {
        let sdr = vk::ColorSpaceKHR::SRGB_NONLINEAR;
        let pq = vk::ColorSpaceKHR::HDR10_ST2084_EXT;
        let linear = vk::ColorSpaceKHR::EXTENDED_SRGB_LINEAR_EXT;
        let ten = vk::Format::A2B10G10R10_UNORM_PACK32;
        let deep = vk::Format::R16G16B16A16_SFLOAT;
        assert_eq!(
            coding(vk::Format::B8G8R8A8_UNORM, sdr, 240),
            Some(Coding::Srgb)
        );
        // White is 1.0 there, whatever the display's white is.
        assert_eq!(
            coding(vk::Format::B8G8R8A8_SRGB, sdr, 240),
            Some(Coding::Scrgb(80))
        );
        assert_eq!(coding(ten, sdr, 240), Some(Coding::Srgb));
        assert_eq!(coding(ten, pq, 0), Some(Coding::Hdr10(203)));
        assert_eq!(coding(deep, linear, 240), Some(Coding::Scrgb(240)));
        assert_eq!(coding(deep, vk::ColorSpaceKHR::BT709_LINEAR_EXT, 0), None);
    }
}
