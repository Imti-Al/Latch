//! Minimal windowed Vulkan clear/present target for tools\vulkan-check.ps1.
//! `--delay N` waits N seconds after instance creation so the engine can arm before device creation.
//! `--offscreen` first creates an instance that cannot present and keeps it; `--d3d11` loads
//! Direct3D 11. `--present-d3d11` presents with Direct3D 11 instead of Vulkan, beside the offscreen
//! instance, or with `--surface` beside one that could present. `--recreate N` replaces the swapchain
//! every N seconds, with `--resize` in a window of another size, `--api10` asks for Vulkan 1.0.
//! `--unorm`, `--scrgb` and `--pq` choose another swapchain format than sRGB, `--no-attachment` leaves
//! COLOR_ATTACHMENT out of its usage. `--compute` presents from a queue without graphics,
//! `--immediate` without waiting for the display. The longest frame and the time spent in
//! vkQueuePresentKHR are printed at the end: a capture that starts in the middle must not stall the app.

use std::io::Write;
use std::time::{Duration, Instant};

use ash::{Entry, vk};
use windows::Win32::Foundation::{HMODULE, HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::Graphics::Direct3D::{
    D3D_DRIVER_TYPE, D3D_DRIVER_TYPE_HARDWARE, D3D_FEATURE_LEVEL,
};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_SDK_VERSION, ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_MODE_DESC, DXGI_SAMPLE_DESC,
};
use windows::Win32::Graphics::Dxgi::{
    DXGI_PRESENT, DXGI_SWAP_CHAIN_DESC, DXGI_USAGE_RENDER_TARGET_OUTPUT, IDXGISwapChain,
};
use windows::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress, LoadLibraryW};
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{HRESULT, s, w};

fn vk_error(error: vk::Result) -> String {
    format!("Vulkan error {}", error.as_raw())
}

fn main() {
    if let Err(error) = run() {
        eprintln!("vk_target failed: {error}");
        std::process::exit(1);
    }
}

unsafe extern "system" fn window_proc(
    window: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    unsafe { DefWindowProcW(window, message, wparam, lparam) }
}

type CreateDeviceAndSwapChain = unsafe extern "system" fn(
    *mut std::ffi::c_void,
    D3D_DRIVER_TYPE,
    HMODULE,
    u32,
    *const D3D_FEATURE_LEVEL,
    u32,
    u32,
    *const DXGI_SWAP_CHAIN_DESC,
    *mut Option<IDXGISwapChain>,
    *mut Option<ID3D11Device>,
    *mut D3D_FEATURE_LEVEL,
    *mut Option<ID3D11DeviceContext>,
) -> HRESULT;

/// Clears and presents `window` with Direct3D 11, like a game that uses Vulkan only on the side.
unsafe fn present_d3d11(window: HWND, seconds: u64) -> Result<(), String> {
    unsafe {
        let description = DXGI_SWAP_CHAIN_DESC {
            BufferDesc: DXGI_MODE_DESC {
                Width: 640,
                Height: 360,
                Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                ..Default::default()
            },
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
            BufferCount: 2,
            OutputWindow: window,
            Windowed: true.into(),
            ..Default::default()
        };
        // Loaded here, not imported: without these options the app must stay free of Direct3D.
        let d3d11 = LoadLibraryW(w!("d3d11.dll")).map_err(|error| error.to_string())?;
        let create: Option<CreateDeviceAndSwapChain> =
            std::mem::transmute(GetProcAddress(d3d11, s!("D3D11CreateDeviceAndSwapChain")));
        let create = create.ok_or("no D3D11CreateDeviceAndSwapChain")?;
        let (mut swapchain, mut device, mut context) = (None, None, None);
        create(
            std::ptr::null_mut(),
            D3D_DRIVER_TYPE_HARDWARE,
            Default::default(),
            0,
            std::ptr::null(),
            0,
            D3D11_SDK_VERSION,
            &description,
            &mut swapchain,
            &mut device,
            std::ptr::null_mut(),
            &mut context,
        )
        .ok()
        .map_err(|error| error.to_string())?;
        let (swapchain, device, context) = (
            swapchain.ok_or("no swapchain")?,
            device.ok_or("no device")?,
            context.ok_or("no context")?,
        );
        let buffer: ID3D11Texture2D = swapchain.GetBuffer(0).map_err(|error| error.to_string())?;
        let mut view = None;
        device
            .CreateRenderTargetView(&buffer, None, Some(&mut view))
            .map_err(|error| error.to_string())?;
        let view = view.ok_or("no render target view")?;
        let started = Instant::now();
        let mut frame = 0u32;
        while started.elapsed() < Duration::from_secs(seconds) {
            let mut message = MSG::default();
            while PeekMessageW(&mut message, None, 0, 0, PM_REMOVE).as_bool() {
                DispatchMessageW(&message);
            }
            frame += 1;
            context.ClearRenderTargetView(&view, &[(frame % 120) as f32 / 120.0, 0.15, 0.35, 1.0]);
            swapchain
                .Present(1, DXGI_PRESENT(0))
                .ok()
                .map_err(|error| error.to_string())?;
        }
        Ok(())
    }
}

fn run() -> Result<(), String> {
    let args: Vec<String> = std::env::args().collect();
    let seconds = args
        .get(1)
        .and_then(|value| value.parse::<u64>().ok())
        .unwrap_or(5);
    let delay = args
        .windows(2)
        .find(|pair| pair[0] == "--delay")
        .and_then(|pair| pair[1].parse::<u64>().ok())
        .unwrap_or(0);
    let recreate = args
        .windows(2)
        .find(|pair| pair[0] == "--recreate")
        .and_then(|pair| pair[1].parse::<u64>().ok())
        .map(Duration::from_secs);
    let present_delay = args
        .windows(2)
        .find(|pair| pair[0] == "--present-delay")
        .and_then(|pair| pair[1].parse::<u64>().ok())
        .unwrap_or(0);
    let entry = unsafe { Entry::load() }.map_err(|error| error.to_string())?;
    unsafe {
        let instance_handle = GetModuleHandleW(None).map_err(|error| error.to_string())?;
        RegisterClassW(&WNDCLASSW {
            lpfnWndProc: Some(window_proc),
            hInstance: instance_handle.into(),
            lpszClassName: w!("LatchVkTarget"),
            ..Default::default()
        });
        let window = CreateWindowExW(
            WINDOW_EX_STYLE::default(),
            w!("LatchVkTarget"),
            w!("Latch Vulkan target"),
            WS_OVERLAPPEDWINDOW | WS_VISIBLE,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            640,
            360,
            None,
            None,
            Some(instance_handle.into()),
            None,
        )
        .map_err(|error| error.to_string())?;
        let has = |name: &str| args.iter().any(|argument| argument == name);
        let application = vk::ApplicationInfo::default().api_version(if has("--api10") {
            vk::API_VERSION_1_0
        } else {
            vk::API_VERSION_1_1
        });
        let _offscreen = if has("--offscreen") {
            let info = vk::InstanceCreateInfo::default().application_info(&application);
            Some(entry.create_instance(&info, None).map_err(vk_error)?)
        } else {
            None
        };
        if has("--d3d11") {
            LoadLibraryW(w!("d3d11.dll")).map_err(|error| error.to_string())?;
        }
        if has("--present-d3d11") && !has("--surface") {
            println!("vk_target instance-ready pid={}", std::process::id());
            let _ = std::io::stdout().flush();
            return present_d3d11(window, seconds);
        }
        let mut instance_extensions =
            vec![c"VK_KHR_surface".as_ptr(), c"VK_KHR_win32_surface".as_ptr()];
        if has("--scrgb") || has("--pq") {
            instance_extensions.push(c"VK_EXT_swapchain_colorspace".as_ptr());
        }
        let instance = entry
            .create_instance(
                &vk::InstanceCreateInfo::default()
                    .application_info(&application)
                    .enabled_extension_names(&instance_extensions),
                None,
            )
            .map_err(vk_error)?;
        let surface_functions = ash::khr::win32_surface::Instance::new(&entry, &instance);
        let surface = surface_functions
            .create_win32_surface(
                &vk::Win32SurfaceCreateInfoKHR::default()
                    .hinstance(instance_handle.0 as isize)
                    .hwnd(window.0 as isize),
                None,
            )
            .map_err(vk_error)?;
        println!("vk_target instance-ready pid={}", std::process::id());
        let _ = std::io::stdout().flush();
        if has("--present-d3d11") {
            return present_d3d11(window, seconds);
        }

        let surface_query = ash::khr::surface::Instance::new(&entry, &instance);
        // `--groups` hands the layer physical devices it never saw from vkEnumeratePhysicalDevices.
        let devices = if args.iter().any(|argument| argument == "--groups") {
            let count = instance
                .enumerate_physical_device_groups_len()
                .map_err(vk_error)?;
            let mut groups = vec![vk::PhysicalDeviceGroupProperties::default(); count];
            instance
                .enumerate_physical_device_groups(&mut groups)
                .map_err(vk_error)?;
            groups
                .iter()
                .flat_map(|group| {
                    group.physical_devices[..group.physical_device_count as usize].to_vec()
                })
                .collect()
        } else {
            instance.enumerate_physical_devices().map_err(vk_error)?
        };
        let physical = devices
            .into_iter()
            .find(|physical| {
                instance
                    .get_physical_device_queue_family_properties(*physical)
                    .iter()
                    .enumerate()
                    .any(|(family, properties)| {
                        properties.queue_flags.contains(vk::QueueFlags::GRAPHICS)
                            && surface_query
                                .get_physical_device_surface_support(
                                    *physical,
                                    family as u32,
                                    surface,
                                )
                                .unwrap_or(false)
                    })
            })
            .ok_or("no Vulkan graphics/present queue")?;
        let family = instance
            .get_physical_device_queue_family_properties(physical)
            .iter()
            .enumerate()
            .position(|(family, properties)| {
                let graphics = properties.queue_flags.contains(vk::QueueFlags::GRAPHICS);
                let compute = properties.queue_flags.contains(vk::QueueFlags::COMPUTE);
                if has("--compute") {
                    let presents = surface_query.get_physical_device_surface_support(
                        physical,
                        family as u32,
                        surface,
                    );
                    compute && !graphics && presents.unwrap_or(false)
                } else {
                    graphics
                }
            })
            .ok_or("no such Vulkan queue")? as u32;
        if delay != 0 {
            std::thread::sleep(Duration::from_secs(delay));
        }
        let priorities = [1.0f32];
        let queues = [vk::DeviceQueueCreateInfo::default()
            .queue_family_index(family)
            .queue_priorities(&priorities)];
        let device_extensions = [c"VK_KHR_swapchain".as_ptr()];
        eprintln!("vk_target creating-device");
        let device = instance
            .create_device(
                physical,
                &vk::DeviceCreateInfo::default()
                    .queue_create_infos(&queues)
                    .enabled_extension_names(&device_extensions),
                None,
            )
            .map_err(vk_error)?;
        let external_memory = (instance.fp_v1_0().get_device_proc_addr)(
            device.handle(),
            c"vkGetMemoryWin32HandlePropertiesKHR".as_ptr(),
        )
        .is_some() as u32;
        eprintln!("vk_target device-ready external_memory_fn={external_memory}");
        let queue = device.get_device_queue(family, 0);
        let swapchain_functions = ash::khr::swapchain::Device::new(&instance, &device);
        let capabilities = surface_query
            .get_physical_device_surface_capabilities(physical, surface)
            .map_err(vk_error)?;
        let formats = surface_query
            .get_physical_device_surface_formats(physical, surface)
            .map_err(vk_error)?;
        let format = formats
            .iter()
            .copied()
            .find(|format| {
                let srgb = vk::ColorSpaceKHR::SRGB_NONLINEAR;
                let (wanted, space) = if has("--unorm") {
                    (vk::Format::B8G8R8A8_UNORM, srgb)
                } else if has("--scrgb") {
                    let linear = vk::ColorSpaceKHR::EXTENDED_SRGB_LINEAR_EXT;
                    (vk::Format::R16G16B16A16_SFLOAT, linear)
                } else if has("--pq") {
                    let pq = vk::ColorSpaceKHR::HDR10_ST2084_EXT;
                    (vk::Format::A2B10G10R10_UNORM_PACK32, pq)
                } else {
                    (vk::Format::B8G8R8A8_SRGB, srgb)
                };
                format.format == wanted && format.color_space == space
            })
            .or_else(|| formats.first().copied())
            .ok_or("no Vulkan surface format")?;
        let image_count =
            (capabilities.min_image_count + 1)
                .max(2)
                .min(if capabilities.max_image_count == 0 {
                    u32::MAX
                } else {
                    capabilities.max_image_count
                });
        // Without TRANSFER_SRC, like most games: adding it is the layer's job.
        let create_swapchain = |old: vk::SwapchainKHR| {
            let mut extent = surface_query
                .get_physical_device_surface_capabilities(physical, surface)
                .map_err(vk_error)?
                .current_extent;
            if extent.width == u32::MAX {
                (extent.width, extent.height) = (640, 360);
            }
            swapchain_functions
                .create_swapchain(
                    &vk::SwapchainCreateInfoKHR::default()
                        .surface(surface)
                        .min_image_count(image_count)
                        .image_format(format.format)
                        .image_color_space(format.color_space)
                        .image_extent(extent)
                        .image_array_layers(1)
                        .image_usage(if has("--no-attachment") {
                            vk::ImageUsageFlags::TRANSFER_DST
                        } else {
                            vk::ImageUsageFlags::COLOR_ATTACHMENT
                                | vk::ImageUsageFlags::TRANSFER_DST
                        })
                        .image_sharing_mode(vk::SharingMode::EXCLUSIVE)
                        .pre_transform(capabilities.current_transform)
                        .composite_alpha(vk::CompositeAlphaFlagsKHR::OPAQUE)
                        .present_mode(if has("--immediate") {
                            vk::PresentModeKHR::IMMEDIATE
                        } else {
                            vk::PresentModeKHR::FIFO
                        })
                        .clipped(true)
                        .old_swapchain(old),
                    None,
                )
                .map_err(vk_error)
        };
        let mut swapchain = create_swapchain(vk::SwapchainKHR::null())?;
        eprintln!(
            "vk_target swapchain-ready format={} space={}",
            format.format.as_raw(),
            format.color_space.as_raw()
        );
        if present_delay != 0 {
            std::thread::sleep(Duration::from_secs(present_delay));
        }
        let mut images = swapchain_functions
            .get_swapchain_images(swapchain)
            .map_err(vk_error)?;
        let pool = device
            .create_command_pool(
                &vk::CommandPoolCreateInfo::default()
                    .queue_family_index(family)
                    .flags(vk::CommandPoolCreateFlags::RESET_COMMAND_BUFFER),
                None,
            )
            .map_err(vk_error)?;
        let command = device
            .allocate_command_buffers(
                &vk::CommandBufferAllocateInfo::default()
                    .command_pool(pool)
                    .level(vk::CommandBufferLevel::PRIMARY)
                    .command_buffer_count(1),
            )
            .map_err(vk_error)?[0];
        let acquire = device
            .create_semaphore(&vk::SemaphoreCreateInfo::default(), None)
            .map_err(vk_error)?;
        let rendered = device
            .create_semaphore(&vk::SemaphoreCreateInfo::default(), None)
            .map_err(vk_error)?;
        let fence = device
            .create_fence(&vk::FenceCreateInfo::default(), None)
            .map_err(vk_error)?;
        let mut initialized = vec![false; images.len()];
        let started = Instant::now();
        let mut frame = 0u64;
        let (mut last_present, mut longest) = (Instant::now(), Duration::ZERO);
        let mut created = Instant::now();
        let mut large = false;
        let mut present_times = Vec::with_capacity(1 << 20);
        while started.elapsed().as_secs() < seconds {
            if recreate.is_some_and(|every| created.elapsed() >= every) {
                device.device_wait_idle().map_err(vk_error)?;
                if has("--resize") {
                    large = !large;
                    let (width, height) = if large { (960, 540) } else { (640, 360) };
                    let flags = SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE;
                    SetWindowPos(window, None, 0, 0, width, height, flags)
                        .map_err(|error| error.to_string())?;
                }
                let old = swapchain;
                swapchain = create_swapchain(old)?;
                swapchain_functions.destroy_swapchain(old, None);
                images = swapchain_functions
                    .get_swapchain_images(swapchain)
                    .map_err(vk_error)?;
                initialized = vec![false; images.len()];
                created = Instant::now();
            }
            let mut message = MSG::default();
            while PeekMessageW(&mut message, None, 0, 0, PM_REMOVE).as_bool() {
                let _ = TranslateMessage(&message);
                DispatchMessageW(&message);
            }
            let (index, _) = swapchain_functions
                .acquire_next_image(swapchain, u64::MAX, acquire, vk::Fence::null())
                .map_err(vk_error)?;
            let image = images[index as usize];
            device
                .reset_command_buffer(command, vk::CommandBufferResetFlags::empty())
                .map_err(vk_error)?;
            device
                .begin_command_buffer(
                    command,
                    &vk::CommandBufferBeginInfo::default()
                        .flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT),
                )
                .map_err(vk_error)?;
            let range = vk::ImageSubresourceRange {
                aspect_mask: vk::ImageAspectFlags::COLOR,
                base_mip_level: 0,
                level_count: 1,
                base_array_layer: 0,
                layer_count: 1,
            };
            let before = vk::ImageMemoryBarrier::default()
                .dst_access_mask(vk::AccessFlags::TRANSFER_WRITE)
                .old_layout(if initialized[index as usize] {
                    vk::ImageLayout::PRESENT_SRC_KHR
                } else {
                    vk::ImageLayout::UNDEFINED
                })
                .new_layout(vk::ImageLayout::TRANSFER_DST_OPTIMAL)
                .image(image)
                .subresource_range(range);
            device.cmd_pipeline_barrier(
                command,
                vk::PipelineStageFlags::TOP_OF_PIPE,
                vk::PipelineStageFlags::TRANSFER,
                vk::DependencyFlags::empty(),
                &[],
                &[],
                &[before],
            );
            let shade = (frame % 120) as f32 / 120.0;
            device.cmd_clear_color_image(
                command,
                image,
                vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                &vk::ClearColorValue {
                    float32: [0.35, shade, 0.15, 1.0],
                },
                &[range],
            );
            let after = vk::ImageMemoryBarrier::default()
                .src_access_mask(vk::AccessFlags::TRANSFER_WRITE)
                .dst_access_mask(vk::AccessFlags::MEMORY_READ)
                .old_layout(vk::ImageLayout::TRANSFER_DST_OPTIMAL)
                .new_layout(vk::ImageLayout::PRESENT_SRC_KHR)
                .image(image)
                .subresource_range(range);
            device.cmd_pipeline_barrier(
                command,
                vk::PipelineStageFlags::TRANSFER,
                vk::PipelineStageFlags::BOTTOM_OF_PIPE,
                vk::DependencyFlags::empty(),
                &[],
                &[],
                &[after],
            );
            device.end_command_buffer(command).map_err(vk_error)?;
            let waits = [acquire];
            let stages = [vk::PipelineStageFlags::TRANSFER];
            let signals = [rendered];
            let commands = [command];
            device
                .queue_submit(
                    queue,
                    &[vk::SubmitInfo::default()
                        .wait_semaphores(&waits)
                        .wait_dst_stage_mask(&stages)
                        .command_buffers(&commands)
                        .signal_semaphores(&signals)],
                    fence,
                )
                .map_err(vk_error)?;
            let present_waits = [rendered];
            let present_swapchains = [swapchain];
            let indices = [index];
            let presenting = Instant::now();
            let result = swapchain_functions.queue_present(
                queue,
                &vk::PresentInfoKHR::default()
                    .wait_semaphores(&present_waits)
                    .swapchains(&present_swapchains)
                    .image_indices(&indices),
            );
            let present_time = presenting.elapsed();
            if let Err(error) = result {
                return Err(vk_error(error));
            }
            device
                .wait_for_fences(&[fence], true, u64::MAX)
                .map_err(vk_error)?;
            device.reset_fences(&[fence]).map_err(vk_error)?;
            initialized[index as usize] = true;
            frame += 1;
            // The first second is the app's own start.
            if started.elapsed() > Duration::from_secs(1) {
                longest = longest.max(last_present.elapsed());
                present_times.push(present_time);
            }
            last_present = Instant::now();
        }
        eprintln!("vk_target draining presents={frame}");
        device.device_wait_idle().map_err(vk_error)?;
        device.destroy_fence(fence, None);
        device.destroy_semaphore(rendered, None);
        device.destroy_semaphore(acquire, None);
        device.destroy_command_pool(pool, None);
        swapchain_functions.destroy_swapchain(swapchain, None);
        device.destroy_device(None);
        surface_query.destroy_surface(surface, None);
        instance.destroy_instance(None);
        let _ = DestroyWindow(window);
        present_times.sort_unstable();
        let micros = |time: Duration| time.as_secs_f64() * 1e6;
        let count = present_times.len().max(1);
        let at = |part: usize| {
            micros(
                present_times
                    .get(count * part / 1000)
                    .copied()
                    .unwrap_or_default(),
            )
        };
        eprintln!(
            "vk_target presents={frame} external_memory_fn={external_memory} longest_frame_ms={} present_us mean={:.1} median={:.1} p99.9={:.1} worst={:.1}",
            longest.as_millis(),
            micros(present_times.iter().sum()) / count as f64,
            at(500),
            at(999),
            micros(present_times.last().copied().unwrap_or_default())
        );
    }
    Ok(())
}
