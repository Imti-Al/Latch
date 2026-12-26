//! Vulkan capture on the engine's request into Latch's existing two-slot D3D11 shared-texture protocol.

use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::ffi::{CStr, c_void};
use std::sync::atomic::Ordering;
use std::sync::{LazyLock, Mutex, MutexGuard};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use ash::{vk, vk::Handle};
use latch_hook::{
    FREE, ProducerSession, ProducerSharedTexture, READY, SharedControl, SlotState, qpc_100ns,
};
use windows::Win32::Foundation::{E_NOINTERFACE, HANDLE, HMODULE};
use windows::Win32::Graphics::Direct3D::{
    D3D_DRIVER_TYPE, D3D_DRIVER_TYPE_UNKNOWN, D3D_FEATURE_LEVEL, D3D_FEATURE_LEVEL_11_0,
};
use windows::Win32::Graphics::Direct3D11::{D3D11_SDK_VERSION, ID3D11Device, ID3D11DeviceContext};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_R8G8B8A8_UNORM,
    DXGI_FORMAT_R10G10B10A2_UNORM, DXGI_FORMAT_R16G16B16A16_FLOAT,
};
use windows::Win32::Graphics::Dxgi::{IDXGIAdapter, IDXGIFactory1};
use windows::Win32::System::LibraryLoader::{
    GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS, GET_MODULE_HANDLE_EX_FLAG_PIN, GetModuleHandleExW,
    GetProcAddress, LoadLibraryW,
};
use windows::Win32::System::SystemInformation::GetSystemDirectoryW;
use windows::core::{GUID, HRESULT, HSTRING, Interface, PCWSTR, s};

const HANDLE_TYPE: vk::ExternalMemoryHandleTypeFlags =
    vk::ExternalMemoryHandleTypeFlags::D3D11_TEXTURE;
const FRAMES_IN_FLIGHT: usize = 4;
/// How often a presenting game looks for the engine's request (one failed `OpenEventW`).
const REQUEST_INTERVAL: Duration = Duration::from_millis(250);
const SECOND_100NS: i64 = 10_000_000;
const E_CAPTURE: u32 = E_NOINTERFACE.0 as u32;

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

static PRODUCER: LazyLock<Mutex<Option<ProducerSession>>> = LazyLock::new(|| Mutex::new(None));

fn producer_parts() -> Result<(*mut SharedControl, HANDLE), String> {
    let mut producer = lock(&PRODUCER);
    if producer.is_none() {
        *producer = Some(ProducerSession::open()?);
    }
    let producer = producer.as_ref().expect("producer initialized");
    Ok((producer.control(), producer.event()))
}

fn record_fault(code: u32, step: u32) {
    match producer_parts() {
        Ok((control, _)) => unsafe {
            (*control).last_step = step;
            PRODUCER
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .as_ref()
                .expect("producer initialized")
                .fault(code);
        },
        Err(error) => eprintln!("latch-vk-layer: cannot publish capture fault: {error}"),
    }
}

fn debug(step: u32, error: &str) {
    if std::env::var_os("LATCH_VK_DEBUG").is_some() {
        eprintln!("latch-vk-layer: capture failed at step {step}: {error}");
    }
}

/// The device extensions that capture needs, or the step to report why it cannot work.
pub fn interop_extensions(
    instance: &ash::Instance,
    physical: vk::PhysicalDevice,
    api_version: u32,
) -> Result<[&'static CStr; 2], u32> {
    // shortcut: Vulkan 1.0 apps fall back; add the KHR capabilities chain if one matters.
    if api_version < vk::API_VERSION_1_1
        || unsafe { instance.get_physical_device_properties(physical) }.api_version
            < vk::API_VERSION_1_1
    {
        return Err(10);
    }
    let available =
        unsafe { instance.enumerate_device_extension_properties(physical) }.map_err(|_| 11u32)?;
    let supported = |name: &CStr| {
        available.iter().any(|property| {
            let extension = unsafe { CStr::from_ptr(property.extension_name.as_ptr()) };
            extension == name
        })
    };
    let wanted = [c"VK_KHR_external_memory_win32", c"VK_KHR_win32_keyed_mutex"];
    for (name, step) in wanted.into_iter().zip([12, 13]) {
        if !supported(name) {
            return Err(step);
        }
    }
    Ok(wanted)
}

/// The loader's `PFN_vkSetDeviceLoaderData`.
pub type SetDeviceLoaderData = unsafe extern "system" fn(vk::Device, *mut c_void) -> vk::Result;

struct SwapchainInfo {
    images: Vec<vk::Image>,
    extent: vk::Extent2D,
    format: vk::Format,
    color_space: vk::ColorSpaceKHR,
}

/// Capture of one Vulkan device. Nothing is allocated until the engine asks for the process, and
/// the shared slots are freed when it stops asking.
pub struct CaptureState {
    instance: ash::Instance,
    physical: vk::PhysicalDevice,
    next_gdpa: vk::PFN_vkGetDeviceProcAddr,
    set_loader_data: Option<SetDeviceLoaderData>,
    eligible: bool,
    /// The device was created with the interop extensions.
    capable: bool,
    /// Why it was not, for the control block.
    fault: u32,
    requested: bool,
    last_request_check: Instant,
    swaps: HashMap<u64, SwapchainInfo>,
    /// Kept after the first capture: creating it again would cost every later start.
    d3d: Option<ID3D11Device>,
    build: Option<Build>,
    /// Swapchain whose slots could not be built.
    failed: Option<vk::SwapchainKHR>,
    active: Option<ActiveCapture>,
    /// Slots the GPU may still be writing to.
    retired: Vec<ActiveCapture>,
    /// By queue family; these live until the device is destroyed, because nothing tells when a
    /// present has finished waiting for a semaphore.
    frames: HashMap<u32, CommandFrames>,
    pacer: Option<latch_shared::FramePacer>,
    sequence: u64,
    retry_after: i64,
    /// When the engine last gave slots back.
    returned: i64,
}

impl CaptureState {
    pub fn new(
        instance: ash::Instance,
        physical: vk::PhysicalDevice,
        eligible: bool,
        interop: Result<(), u32>,
        next_gdpa: vk::PFN_vkGetDeviceProcAddr,
        set_loader_data: Option<SetDeviceLoaderData>,
    ) -> Self {
        Self {
            instance,
            physical,
            next_gdpa,
            set_loader_data,
            eligible,
            capable: eligible && interop.is_ok(),
            fault: interop.err().unwrap_or(0),
            requested: false,
            last_request_check: Instant::now(),
            swaps: HashMap::new(),
            d3d: None,
            build: None,
            failed: None,
            active: None,
            retired: Vec::new(),
            frames: HashMap::new(),
            pacer: None,
            sequence: 0,
            retry_after: 0,
            returned: 0,
        }
    }

    /// Follows the engine's request. Returns whether it was just confirmed: only then are lasting
    /// faults reported, so every new request hears about them and an idle process publishes nothing.
    fn refresh_request(&mut self, force: bool) -> bool {
        if !self.eligible || (!force && self.last_request_check.elapsed() < REQUEST_INTERVAL) {
            return false;
        }
        self.last_request_check = Instant::now();
        let requested = crate::request_exists();
        if self.requested && !requested {
            self.retire_active();
            self.abandon_build();
            self.failed = None;
            self.pacer = None;
        }
        self.requested = requested;
        requested
    }

    pub fn capture_capable(&self) -> bool {
        self.capable
    }

    pub fn create_swapchain(
        &mut self,
        device: &ash::Device,
        swapchain: vk::SwapchainKHR,
        info: &vk::SwapchainCreateInfoKHR<'_>,
        get_images: vk::PFN_vkGetSwapchainImagesKHR,
        copyable: bool,
    ) {
        let confirmed = self.refresh_request(true);
        // The game has moved on, whether or not it destroys the old one soon.
        if self
            .active
            .as_ref()
            .is_some_and(|active| active.swapchain == info.old_swapchain)
        {
            self.retire_active();
        }
        if !self.capable || !copyable {
            if confirmed {
                record_fault(E_CAPTURE, if self.capable { 21 } else { self.fault });
            }
            return;
        }
        let mut count = 0;
        if unsafe { get_images(device.handle(), swapchain, &mut count, std::ptr::null_mut()) }
            != vk::Result::SUCCESS
        {
            return;
        }
        let mut images = vec![vk::Image::null(); count as usize];
        let result =
            unsafe { get_images(device.handle(), swapchain, &mut count, images.as_mut_ptr()) };
        if result == vk::Result::SUCCESS || result == vk::Result::INCOMPLETE {
            images.truncate(count as usize);
            self.swaps.insert(
                swapchain.as_raw(),
                SwapchainInfo {
                    images,
                    extent: info.image_extent,
                    format: info.image_format,
                    color_space: info.image_color_space,
                },
            );
        }
    }

    /// The game destroys the device: no other thread uses it or its queues any more.
    pub fn shutdown(&mut self, device: &ash::Device) {
        self.abandon_build();
        if let Some(build) = self.build.take() {
            let _ = build.worker.join();
        }
        self.retire_active();
        if !self.frames.is_empty() {
            unsafe {
                let _ = device.device_wait_idle();
            }
        }
        self.retired.clear();
        self.frames.clear();
        self.d3d = None;
        self.swaps.clear();
        self.capable = false;
    }

    pub fn destroy_swapchain(&mut self, device: &ash::Device, swapchain: vk::SwapchainKHR) {
        if self.swaps.remove(&swapchain.as_raw()).is_none() {
            return;
        }
        if self
            .active
            .as_ref()
            .is_some_and(|active| active.swapchain == swapchain)
        {
            self.retire_active();
        }
        if self
            .build
            .as_ref()
            .is_some_and(|build| build.swapchain == swapchain)
        {
            self.abandon_build();
        }
        if self.failed == Some(swapchain) {
            self.failed = None;
        }
        // The game only knows that its own work is done; a copy may still read these images.
        let fences: Vec<_> = self
            .frames
            .values()
            .flat_map(|frames| &frames.frames)
            .filter(|frame| frame.in_flight.is_some())
            .map(|frame| frame.fence)
            .collect();
        if !fences.is_empty() {
            let _ = unsafe { device.wait_for_fences(&fences, true, 1_000_000_000) };
        }
        self.free_retired();
    }

    /// Withdraws the current slots from the engine; they are freed once no copy uses them.
    fn retire_active(&mut self) {
        if let Some(active) = self.active.take() {
            for slot in unsafe { &(*active.control).slots } {
                slot.set_state(SlotState::Faulted);
                slot.generation_atomic().store(0, Ordering::Release);
            }
            self.retired.push(active);
        }
    }

    fn free_retired(&mut self) {
        if self.retired.is_empty() {
            return;
        }
        for frames in self.frames.values_mut() {
            frames.settle();
        }
        let before = self.retired.len();
        let frames = &self.frames;
        self.retired.retain(|retired| {
            frames
                .values()
                .flat_map(|frames| &frames.frames)
                .any(|frame| frame.in_flight == Some(retired.generation))
        });
        if self.retired.len() != before {
            self.flush_d3d();
        }
    }

    /// D3D11 frees released textures only with the next flush, and nothing else submits here.
    fn flush_d3d(&self) {
        if let Some(d3d) = &self.d3d {
            unsafe {
                if let Ok(context) = d3d.GetImmediateContext() {
                    context.Flush();
                }
            }
        }
    }

    fn abandon_build(&mut self) {
        if let Some(build) = &mut self.build {
            build.abandoned = true;
        }
    }

    /// Builds the slots on a thread of their own: creating a D3D11 device takes many frames, and a
    /// running game would stall. One at a time, so an abandoned build delays the next one.
    fn start_build(&mut self, device: &ash::Device, swapchain: vk::SwapchainKHR) {
        let Some(info) = self.swaps.get(&swapchain.as_raw()) else {
            return;
        };
        let (extent, format, color_space) = (info.extent, info.format, info.color_space);
        let (device, instance) = (device.clone(), self.instance.clone());
        let (physical, next_gdpa, d3d) = (self.physical, self.next_gdpa, self.d3d.clone());
        // The loader may unload this DLL with the last instance, also from under a running thread.
        let mut module = HMODULE::default();
        let pinned = unsafe {
            GetModuleHandleExW(
                GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS | GET_MODULE_HANDLE_EX_FLAG_PIN,
                PCWSTR(record_fault as *const () as *const u16),
                &mut module,
            )
        };
        if let Err(error) = pinned {
            return self.fail(swapchain, &error.to_string());
        }
        let worker = std::thread::Builder::new()
            .name("latch-vk-build".into())
            .spawn(move || {
                Built::new(
                    device,
                    &instance,
                    physical,
                    d3d,
                    extent,
                    format,
                    color_space,
                    next_gdpa,
                )
            });
        match worker {
            Ok(worker) => {
                self.build = Some(Build {
                    swapchain,
                    worker,
                    abandoned: false,
                })
            }
            Err(error) => self.fail(swapchain, &error.to_string()),
        }
    }

    fn finish_build(&mut self) {
        let Some(build) = self.build.take_if(|build| build.worker.is_finished()) else {
            return;
        };
        let built = build
            .worker
            .join()
            .unwrap_or_else(|_| Err("the build thread ended early".into()));
        match built {
            Ok(built) => {
                self.d3d = Some(built.d3d.clone());
                if build.abandoned {
                    drop(built);
                    self.flush_d3d();
                    return;
                }
                match ActiveCapture::publish(build.swapchain, built) {
                    Ok(active) => self.active = Some(active),
                    Err(error) => self.fail(build.swapchain, &error),
                }
            }
            Err(error) => {
                self.d3d = None;
                if !build.abandoned {
                    self.fail(build.swapchain, &error);
                }
            }
        }
    }

    fn fail(&mut self, swapchain: vk::SwapchainKHR, error: &str) {
        self.failed = Some(swapchain);
        debug(30, error);
        record_fault(E_CAPTURE, 30);
    }

    /// Returns the semaphore the downstream present must wait on, or `None` for exact pass-through.
    pub fn present(
        &mut self,
        device: &ash::Device,
        queue: vk::Queue,
        queue_family: u32,
        info: &vk::PresentInfoKHR<'_>,
    ) -> Option<vk::Semaphore> {
        let confirmed = self.refresh_request(false);
        self.free_retired();
        self.finish_build();
        if !self.requested || info.swapchain_count == 0 {
            return None;
        }
        if !self.capable {
            if confirmed {
                record_fault(E_CAPTURE, self.fault);
            }
            return None;
        }
        let now = qpc_100ns();
        if now < self.retry_after {
            return None;
        }
        let swaps =
            unsafe { std::slice::from_raw_parts(info.p_swapchains, info.swapchain_count as usize) };
        let indices = unsafe {
            std::slice::from_raw_parts(info.p_image_indices, info.swapchain_count as usize)
        };
        let known = swaps.iter().enumerate().find_map(|(position, swapchain)| {
            self.swaps
                .get(&swapchain.as_raw())
                .map(|info| (position, info))
        });
        let Some((position, swap_info)) = known else {
            // Its images cannot be copied (see `create_swapchain`).
            if confirmed {
                record_fault(E_CAPTURE, 21);
            }
            return None;
        };
        let source = *swap_info.images.get(indices[position] as usize)?;
        let swapchain = swaps[position];
        if self
            .active
            .as_ref()
            .is_none_or(|active| active.swapchain != swapchain)
        {
            // With two swapchains in use the first one stays, until it is idle for a second.
            if self
                .active
                .as_ref()
                .is_some_and(|active| now - active.last_present < SECOND_100NS)
            {
                return None;
            }
            self.retire_active();
            if self.failed == Some(swapchain) {
                if confirmed {
                    record_fault(E_CAPTURE, 30);
                }
            } else if self.build.is_none() {
                self.start_build(device, swapchain);
            }
            return None;
        }
        let active = self.active.as_mut().expect("active capture");
        active.last_present = now;
        let stamp = unsafe { latch_hook::select_frame(&*active.control, &mut self.pacer, now) }?;
        let frames = match self.frames.entry(queue_family) {
            Entry::Occupied(entry) => Ok(entry.into_mut()),
            Entry::Vacant(entry) => CommandFrames::new(device, queue_family, self.set_loader_data)
                .map(|frames| entry.insert(frames)),
        };
        let result = frames.map_err(CaptureError::Failed).and_then(|frames| {
            active.capture(frames, queue, source, info, &mut self.sequence, stamp)
        });
        match result {
            Ok(signal) => signal,
            // Every engine that attaches gives the slots back once: that is no fault, new ones
            // follow at once. An engine that cannot open them keeps doing it: slow down.
            Err(CaptureError::SlotsReturned) => {
                self.retire_active();
                if now - self.returned < SECOND_100NS {
                    self.retry_after = now + SECOND_100NS;
                }
                self.returned = now;
                None
            }
            Err(CaptureError::Failed(error)) => {
                self.retire_active();
                debug(31, &error);
                record_fault(E_CAPTURE, 31);
                self.retry_after = now + SECOND_100NS;
                None
            }
        }
    }
}

struct Build {
    swapchain: vk::SwapchainKHR,
    worker: JoinHandle<Result<Built, String>>,
    /// The result is no longer wanted.
    abandoned: bool,
}

/// Everything slow about a new generation, not yet visible to the engine.
struct Built {
    d3d: ID3D11Device,
    slots: [ImportedSlot; 2],
    extent: vk::Extent2D,
    format: DXGI_FORMAT,
}

// Handles and free-threaded D3D11 objects; the build thread hands them over when it ends.
unsafe impl Send for Built {}

impl Built {
    #[allow(clippy::too_many_arguments)]
    fn new(
        device: ash::Device,
        instance: &ash::Instance,
        physical: vk::PhysicalDevice,
        d3d: Option<ID3D11Device>,
        extent: vk::Extent2D,
        source_format: vk::Format,
        color_space: vk::ColorSpaceKHR,
        next_gdpa: vk::PFN_vkGetDeviceProcAddr,
    ) -> Result<Self, String> {
        // Capture may start long after device creation: anti-cheat may have been loaded since.
        if !crate::check_policy() {
            return Err("the process is excluded from capture".into());
        }
        let (image_format, format) =
            import_format(source_format, color_space).ok_or_else(|| {
                format!(
                    "unsupported swapchain format {} in colour space {}",
                    source_format.as_raw(),
                    color_space.as_raw()
                )
            })?;
        let d3d = match d3d {
            Some(d3d) => d3d,
            None => d3d11_on_vulkan_adapter(instance, physical)?,
        };
        let features = external_format_features(instance, physical, image_format)?;
        let slot = || {
            let shared =
                latch_hook::create_shared_texture(&d3d, extent.width, extent.height, format)
                    .map_err(|error| format!("shared D3D11 texture failed: {error}"))?;
            import_slot(
                &device,
                instance,
                physical,
                shared,
                image_format,
                extent,
                features,
                next_gdpa,
            )
        };
        let slots = [slot()?, slot()?];
        Ok(Self {
            d3d,
            slots,
            extent,
            format,
        })
    }
}

struct ImportedSlot {
    device: ash::Device,
    image: vk::Image,
    memory: vk::DeviceMemory,
    /// Keeps the D3D11 texture and its NT handle alive.
    shared: ProducerSharedTexture,
}

impl Drop for ImportedSlot {
    fn drop(&mut self) {
        unsafe {
            self.device.destroy_image(self.image, None);
            self.device.free_memory(self.memory, None);
        }
    }
}

struct Frame {
    command: vk::CommandBuffer,
    fence: vk::Fence,
    signal: vk::Semaphore,
    /// Generation of the slot a submitted copy writes to, until its fence is seen signalled.
    in_flight: Option<u64>,
}

/// Command buffers for one queue family. Dropped only when the device is idle.
struct CommandFrames {
    device: ash::Device,
    pool: vk::CommandPool,
    frames: Vec<Frame>,
    next: usize,
    queue_family: u32,
}

impl CommandFrames {
    fn new(
        device: &ash::Device,
        queue_family: u32,
        set_loader_data: Option<SetDeviceLoaderData>,
    ) -> Result<Self, String> {
        let pool = unsafe {
            device.create_command_pool(
                &vk::CommandPoolCreateInfo::default()
                    .queue_family_index(queue_family)
                    .flags(vk::CommandPoolCreateFlags::RESET_COMMAND_BUFFER),
                None,
            )
        }
        .map_err(vk_error)?;
        let mut result = Self {
            device: device.clone(),
            pool,
            frames: Vec::with_capacity(FRAMES_IN_FLIGHT),
            next: 0,
            queue_family,
        };
        let commands = unsafe {
            device.allocate_command_buffers(
                &vk::CommandBufferAllocateInfo::default()
                    .command_pool(pool)
                    .level(vk::CommandBufferLevel::PRIMARY)
                    .command_buffer_count(FRAMES_IN_FLIGHT as u32),
            )
        }
        .map_err(vk_error)?;
        for command in commands {
            // Layers below may look a command buffer up by the loader's dispatch pointer, which
            // only the loader can put into objects that a layer creates.
            if let Some(set) = set_loader_data {
                let result = unsafe { set(device.handle(), command.as_raw() as *mut c_void) };
                if result != vk::Result::SUCCESS {
                    return Err(vk_error(result));
                }
            }
            // Pushed before the semaphore exists, so that a failure frees the fence as well.
            let fence = unsafe { device.create_fence(&vk::FenceCreateInfo::default(), None) }
                .map_err(vk_error)?;
            result.frames.push(Frame {
                command,
                fence,
                signal: vk::Semaphore::null(),
                in_flight: None,
            });
            let signal =
                unsafe { device.create_semaphore(&vk::SemaphoreCreateInfo::default(), None) }
                    .map_err(vk_error)?;
            result.frames.last_mut().expect("frame pushed").signal = signal;
        }
        Ok(result)
    }

    /// Notes which copies have finished.
    fn settle(&mut self) {
        for frame in &mut self.frames {
            if frame.in_flight.is_some()
                && matches!(
                    unsafe { self.device.get_fence_status(frame.fence) },
                    Ok(true)
                )
            {
                frame.in_flight = None;
            }
        }
    }
}

impl Drop for CommandFrames {
    fn drop(&mut self) {
        unsafe {
            for frame in &self.frames {
                self.device.destroy_fence(frame.fence, None);
                self.device.destroy_semaphore(frame.signal, None);
            }
            self.device.destroy_command_pool(self.pool, None);
        }
    }
}

enum CaptureError {
    /// The engine marked the slots faulted and expects a new generation.
    SlotsReturned,
    Failed(String),
}

/// One published generation of slots.
struct ActiveCapture {
    swapchain: vk::SwapchainKHR,
    control: *mut SharedControl,
    event: HANDLE,
    slots: [ImportedSlot; 2],
    generation: u64,
    last_present: i64,
    extent: vk::Extent2D,
    initialized: [bool; 2],
}

unsafe impl Send for ActiveCapture {}

impl ActiveCapture {
    fn publish(swapchain: vk::SwapchainKHR, built: Built) -> Result<Self, String> {
        let (control, event) = producer_parts()?;
        // Unique for the life of the process, also when the game replaces its device or unloads
        // this DLL: the engine keeps textures open by generation.
        let generation = qpc_100ns() as u64;
        unsafe {
            (*control).last_width = built.extent.width;
            (*control).last_height = built.extent.height;
            (*control).last_format = built.format.0 as u32;
            (*control).last_step = 0;
            latch_hook::describe_slots(
                generation,
                &mut *control,
                [&built.slots[0].shared, &built.slots[1].shared],
                built.extent.width,
                built.extent.height,
                built.format,
            );
        }
        Ok(Self {
            swapchain,
            control,
            event,
            slots: built.slots,
            generation,
            last_present: generation as i64,
            extent: built.extent,
            initialized: [false; 2],
        })
    }

    fn capture(
        &mut self,
        frames: &mut CommandFrames,
        queue: vk::Queue,
        source: vk::Image,
        present: &vk::PresentInfoKHR<'_>,
        sequence: &mut u64,
        stamp: i64,
    ) -> Result<Option<vk::Semaphore>, CaptureError> {
        frames.settle();
        let count = frames.frames.len();
        let Some(index) = (0..count)
            .map(|offset| (frames.next + offset) % count)
            .find(|&index| frames.frames[index].in_flight.is_none())
        else {
            return Ok(None);
        };
        frames.next = (index + 1) % count;
        let control = unsafe { &mut *self.control };
        // `claim_slot` fails only for a slot the engine marked faulted.
        let Some(slot_index) =
            latch_hook::claim_slot(control).map_err(|_| CaptureError::SlotsReturned)?
        else {
            return Ok(None);
        };
        self.record_and_submit(frames, index, slot_index, queue, source, present)
            .map_err(CaptureError::Failed)?;
        let frame = &mut frames.frames[index];
        frame.in_flight = Some(self.generation);
        latch_hook::publish_slot(control, self.event, slot_index, sequence, stamp);
        self.initialized[slot_index] = true;
        Ok(Some(frame.signal))
    }

    fn record_and_submit(
        &self,
        frames: &CommandFrames,
        frame_index: usize,
        slot_index: usize,
        queue: vk::Queue,
        source: vk::Image,
        present: &vk::PresentInfoKHR<'_>,
    ) -> Result<(), String> {
        // shortcut: cap unusual presents at 16 wait semaphores; use a cached Vec if a game needs more.
        if present.wait_semaphore_count > 16 {
            return Err("present has more than 16 wait semaphores".into());
        }
        let device = &frames.device;
        let queue_family = frames.queue_family;
        let frame = &frames.frames[frame_index];
        unsafe {
            device
                .reset_command_buffer(frame.command, vk::CommandBufferResetFlags::empty())
                .map_err(vk_error)?;
            device
                .begin_command_buffer(
                    frame.command,
                    &vk::CommandBufferBeginInfo::default()
                        .flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT),
                )
                .map_err(vk_error)?;
        }
        let slot = &self.slots[slot_index];
        let color = vk::ImageSubresourceRange {
            aspect_mask: vk::ImageAspectFlags::COLOR,
            base_mip_level: 0,
            level_count: 1,
            base_array_layer: 0,
            layer_count: 1,
        };
        let src_before = vk::ImageMemoryBarrier::default()
            .src_access_mask(vk::AccessFlags::MEMORY_READ)
            .dst_access_mask(vk::AccessFlags::TRANSFER_READ)
            .old_layout(vk::ImageLayout::PRESENT_SRC_KHR)
            .new_layout(vk::ImageLayout::TRANSFER_SRC_OPTIMAL)
            .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
            .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
            .image(source)
            .subresource_range(color);
        let dst_before = vk::ImageMemoryBarrier::default()
            .src_access_mask(vk::AccessFlags::empty())
            .dst_access_mask(vk::AccessFlags::TRANSFER_WRITE)
            .old_layout(if self.initialized[slot_index] {
                vk::ImageLayout::GENERAL
            } else {
                vk::ImageLayout::UNDEFINED
            })
            .new_layout(vk::ImageLayout::TRANSFER_DST_OPTIMAL)
            .src_queue_family_index(vk::QUEUE_FAMILY_EXTERNAL)
            .dst_queue_family_index(queue_family)
            .image(slot.image)
            .subresource_range(color);
        unsafe {
            device.cmd_pipeline_barrier(
                frame.command,
                vk::PipelineStageFlags::BOTTOM_OF_PIPE,
                vk::PipelineStageFlags::TRANSFER,
                vk::DependencyFlags::empty(),
                &[],
                &[],
                &[src_before, dst_before],
            );
            device.cmd_copy_image(
                frame.command,
                source,
                vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
                slot.image,
                vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                &[vk::ImageCopy {
                    src_subresource: vk::ImageSubresourceLayers {
                        aspect_mask: vk::ImageAspectFlags::COLOR,
                        mip_level: 0,
                        base_array_layer: 0,
                        layer_count: 1,
                    },
                    src_offset: vk::Offset3D::default(),
                    dst_subresource: vk::ImageSubresourceLayers {
                        aspect_mask: vk::ImageAspectFlags::COLOR,
                        mip_level: 0,
                        base_array_layer: 0,
                        layer_count: 1,
                    },
                    dst_offset: vk::Offset3D::default(),
                    extent: vk::Extent3D {
                        width: self.extent.width,
                        height: self.extent.height,
                        depth: 1,
                    },
                }],
            );
        }
        let src_after = vk::ImageMemoryBarrier::default()
            .src_access_mask(vk::AccessFlags::TRANSFER_READ)
            .dst_access_mask(vk::AccessFlags::MEMORY_READ)
            .old_layout(vk::ImageLayout::TRANSFER_SRC_OPTIMAL)
            .new_layout(vk::ImageLayout::PRESENT_SRC_KHR)
            .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
            .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
            .image(source)
            .subresource_range(color);
        let dst_after = vk::ImageMemoryBarrier::default()
            .src_access_mask(vk::AccessFlags::TRANSFER_WRITE)
            .dst_access_mask(vk::AccessFlags::empty())
            .old_layout(vk::ImageLayout::TRANSFER_DST_OPTIMAL)
            .new_layout(vk::ImageLayout::GENERAL)
            .src_queue_family_index(queue_family)
            .dst_queue_family_index(vk::QUEUE_FAMILY_EXTERNAL)
            .image(slot.image)
            .subresource_range(color);
        unsafe {
            device.cmd_pipeline_barrier(
                frame.command,
                vk::PipelineStageFlags::TRANSFER,
                vk::PipelineStageFlags::TOP_OF_PIPE | vk::PipelineStageFlags::BOTTOM_OF_PIPE,
                vk::DependencyFlags::empty(),
                &[],
                &[],
                &[src_after, dst_after],
            );
            device.end_command_buffer(frame.command).map_err(vk_error)?;
        }

        let wait_count = present.wait_semaphore_count as usize;
        let wait_stages = [vk::PipelineStageFlags::TRANSFER; 16];
        let commands = [frame.command];
        let signals = [frame.signal];
        let acquire_memories = [slot.memory];
        let acquire_keys = [FREE];
        let acquire_timeouts = [0u32];
        let release_memories = [slot.memory];
        let release_keys = [READY];
        let mut keyed = vk::Win32KeyedMutexAcquireReleaseInfoKHR::default()
            .acquire_syncs(&acquire_memories)
            .acquire_keys(&acquire_keys)
            .acquire_timeouts(&acquire_timeouts)
            .release_syncs(&release_memories)
            .release_keys(&release_keys);
        let submit = vk::SubmitInfo::default()
            .wait_semaphores(unsafe {
                crate::slice(present.p_wait_semaphores, present.wait_semaphore_count)
            })
            .wait_dst_stage_mask(&wait_stages[..wait_count])
            .command_buffers(&commands)
            .signal_semaphores(&signals)
            .push_next(&mut keyed);
        unsafe {
            device.reset_fences(&[frame.fence]).map_err(vk_error)?;
            device
                .queue_submit(queue, &[submit], frame.fence)
                .map_err(vk_error)?;
        }
        Ok(())
    }
}

fn vk_error(error: vk::Result) -> String {
    format!("Vulkan call failed: {error:?}")
}

fn import_format(
    format: vk::Format,
    color_space: vk::ColorSpaceKHR,
) -> Option<(vk::Format, DXGI_FORMAT)> {
    match format {
        vk::Format::B8G8R8A8_UNORM | vk::Format::B8G8R8A8_SRGB => {
            Some((vk::Format::B8G8R8A8_UNORM, DXGI_FORMAT_B8G8R8A8_UNORM))
        }
        vk::Format::R8G8B8A8_UNORM | vk::Format::R8G8B8A8_SRGB => {
            Some((vk::Format::R8G8B8A8_UNORM, DXGI_FORMAT_R8G8B8A8_UNORM))
        }
        // A2R10G10B10 has no DXGI twin: the raw copy would swap red and blue.
        vk::Format::A2B10G10R10_UNORM_PACK32 => Some((format, DXGI_FORMAT_R10G10B10A2_UNORM)),
        // The engine reads FP16 as scRGB; any other encoding must use the WGC fallback.
        vk::Format::R16G16B16A16_SFLOAT
            if color_space == vk::ColorSpaceKHR::EXTENDED_SRGB_LINEAR_EXT =>
        {
            Some((format, DXGI_FORMAT_R16G16B16A16_FLOAT))
        }
        _ => None,
    }
}

/// By full path: the game may bring a DXVK of the same name, whose Vulkan calls could wait for a
/// `vkDestroyDevice` that itself waits for the build thread.
fn load_system_dll(name: &str) -> Result<HMODULE, String> {
    let mut directory = [0u16; 260];
    let length = unsafe { GetSystemDirectoryW(Some(&mut directory)) } as usize;
    let directory = directory
        .get(..length)
        .filter(|path| !path.is_empty())
        .ok_or("no system directory")?;
    let path = format!("{}\\{name}", String::from_utf16_lossy(directory));
    unsafe { LoadLibraryW(&HSTRING::from(path)) }.map_err(|error| error.to_string())
}

fn d3d11_on_vulkan_adapter(
    instance: &ash::Instance,
    physical: vk::PhysicalDevice,
) -> Result<ID3D11Device, String> {
    let mut id = vk::PhysicalDeviceIDProperties::default();
    let mut properties = vk::PhysicalDeviceProperties2::default().push_next(&mut id);
    unsafe {
        instance.get_physical_device_properties2(physical, &mut properties);
    }
    if id.device_luid_valid == 0 {
        return Err("Vulkan physical device has no LUID".into());
    }
    type CreateFactory =
        unsafe extern "system" fn(*const GUID, *mut Option<IDXGIFactory1>) -> HRESULT;
    type CreateDevice = unsafe extern "system" fn(
        *mut c_void,
        D3D_DRIVER_TYPE,
        HMODULE,
        u32,
        *const D3D_FEATURE_LEVEL,
        u32,
        u32,
        *mut Option<ID3D11Device>,
        *mut D3D_FEATURE_LEVEL,
        *mut Option<ID3D11DeviceContext>,
    ) -> HRESULT;
    let (create_factory, create_device) = unsafe {
        let dxgi = load_system_dll("dxgi.dll")?;
        let d3d11 = load_system_dll("d3d11.dll")?;
        let factory =
            GetProcAddress(dxgi, s!("CreateDXGIFactory1")).ok_or("CreateDXGIFactory1 not found")?;
        let create =
            GetProcAddress(d3d11, s!("D3D11CreateDevice")).ok_or("D3D11CreateDevice not found")?;
        (
            std::mem::transmute::<_, CreateFactory>(factory),
            std::mem::transmute::<_, CreateDevice>(create),
        )
    };
    let mut factory: Option<IDXGIFactory1> = None;
    unsafe { create_factory(&IDXGIFactory1::IID, &mut factory) }
        .ok()
        .map_err(|error| error.to_string())?;
    let factory = factory.ok_or("CreateDXGIFactory1 returned no factory")?;
    for index in 0.. {
        let Ok(adapter1) = (unsafe { factory.EnumAdapters1(index) }) else {
            break;
        };
        let description = unsafe { adapter1.GetDesc1() }.map_err(|error| error.to_string())?;
        let low = description.AdapterLuid.LowPart.to_ne_bytes();
        let high = description.AdapterLuid.HighPart.to_ne_bytes();
        if id.device_luid[..4] != low || id.device_luid[4..] != high {
            continue;
        }
        let adapter: IDXGIAdapter = adapter1.cast().map_err(|error| error.to_string())?;
        let mut device: Option<ID3D11Device> = None;
        unsafe {
            create_device(
                adapter.as_raw(),
                D3D_DRIVER_TYPE_UNKNOWN,
                HMODULE::default(),
                0,
                [D3D_FEATURE_LEVEL_11_0].as_ptr(),
                1,
                D3D11_SDK_VERSION,
                &mut device,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            )
        }
        .ok()
        .map_err(|error| error.to_string())?;
        return device.ok_or_else(|| "D3D11CreateDevice returned no device".into());
    }
    Err("no DXGI adapter matches the Vulkan LUID".into())
}

fn external_format_features(
    instance: &ash::Instance,
    physical: vk::PhysicalDevice,
    format: vk::Format,
) -> Result<vk::ExternalMemoryFeatureFlags, String> {
    let mut external =
        vk::PhysicalDeviceExternalImageFormatInfo::default().handle_type(HANDLE_TYPE);
    let info = vk::PhysicalDeviceImageFormatInfo2::default()
        .format(format)
        .ty(vk::ImageType::TYPE_2D)
        .tiling(vk::ImageTiling::OPTIMAL)
        .usage(vk::ImageUsageFlags::TRANSFER_DST)
        .push_next(&mut external);
    let mut external_properties = vk::ExternalImageFormatProperties::default();
    let mut properties = vk::ImageFormatProperties2::default().push_next(&mut external_properties);
    unsafe {
        instance
            .get_physical_device_image_format_properties2(physical, &info, &mut properties)
            .map_err(vk_error)?;
    }
    let features = external_properties
        .external_memory_properties
        .external_memory_features;
    if !features.contains(vk::ExternalMemoryFeatureFlags::IMPORTABLE) {
        return Err("D3D11 NT-handle images are not importable".into());
    }
    Ok(features)
}

fn import_slot(
    device: &ash::Device,
    instance: &ash::Instance,
    physical: vk::PhysicalDevice,
    shared: ProducerSharedTexture,
    format: vk::Format,
    extent: vk::Extent2D,
    external_features: vk::ExternalMemoryFeatureFlags,
    next_gdpa: vk::PFN_vkGetDeviceProcAddr,
) -> Result<ImportedSlot, String> {
    let get_handle_properties = unsafe {
        std::mem::transmute::<_, Option<vk::PFN_vkGetMemoryWin32HandlePropertiesKHR>>(next_gdpa(
            device.handle(),
            c"vkGetMemoryWin32HandlePropertiesKHR".as_ptr(),
        ))
    }
    .ok_or("vkGetMemoryWin32HandlePropertiesKHR unavailable")?;
    let mut external = vk::ExternalMemoryImageCreateInfo::default().handle_types(HANDLE_TYPE);
    let image_info = vk::ImageCreateInfo::default()
        .image_type(vk::ImageType::TYPE_2D)
        .format(format)
        .extent(vk::Extent3D {
            width: extent.width,
            height: extent.height,
            depth: 1,
        })
        .mip_levels(1)
        .array_layers(1)
        .samples(vk::SampleCountFlags::TYPE_1)
        .tiling(vk::ImageTiling::OPTIMAL)
        .usage(vk::ImageUsageFlags::TRANSFER_DST)
        .sharing_mode(vk::SharingMode::EXCLUSIVE)
        .initial_layout(vk::ImageLayout::UNDEFINED)
        .push_next(&mut external);
    let image = unsafe { device.create_image(&image_info, None) }.map_err(vk_error)?;
    let allocated = (|| {
        let requirements = unsafe { device.get_image_memory_requirements(image) };
        let mut handle_properties = vk::MemoryWin32HandlePropertiesKHR::default();
        unsafe {
            let result = get_handle_properties(
                device.handle(),
                HANDLE_TYPE,
                shared.handle.0 as isize,
                &mut handle_properties,
            );
            if result != vk::Result::SUCCESS {
                return Err(vk_error(result));
            }
        }
        let bits = requirements.memory_type_bits & handle_properties.memory_type_bits;
        let memory_properties = unsafe { instance.get_physical_device_memory_properties(physical) };
        let mut import = vk::ImportMemoryWin32HandleInfoKHR::default()
            .handle_type(HANDLE_TYPE)
            .handle(shared.handle.0 as isize);
        let dedicated = vk::MemoryDedicatedAllocateInfo::default().image(image);
        if external_features.contains(vk::ExternalMemoryFeatureFlags::DEDICATED_ONLY) {
            import.p_next = (&dedicated as *const vk::MemoryDedicatedAllocateInfo).cast();
        }
        let mut memory = vk::DeviceMemory::null();
        'preferred: for device_local in [true, false] {
            for index in 0..memory_properties.memory_type_count {
                if bits & (1 << index) == 0 {
                    continue;
                }
                let is_local = memory_properties.memory_types[index as usize]
                    .property_flags
                    .contains(vk::MemoryPropertyFlags::DEVICE_LOCAL);
                if is_local != device_local {
                    continue;
                }
                let allocate = vk::MemoryAllocateInfo::default()
                    .allocation_size(requirements.size)
                    .memory_type_index(index)
                    .push_next(&mut import);
                match unsafe { device.allocate_memory(&allocate, None) } {
                    Ok(allocated) => {
                        memory = allocated;
                        break 'preferred;
                    }
                    Err(_) => continue,
                }
            }
        }
        if memory == vk::DeviceMemory::null() {
            return Err("no memory type accepted the imported D3D11 texture".into());
        }
        if let Err(error) = unsafe { device.bind_image_memory(image, memory, 0) } {
            unsafe { device.free_memory(memory, None) };
            return Err(vk_error(error));
        }
        Ok(memory)
    })();
    match allocated {
        Ok(memory) => Ok(ImportedSlot {
            device: device.clone(),
            image,
            memory,
            shared,
        }),
        Err(error) => {
            unsafe { device.destroy_image(image, None) };
            Err(error)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn srgb_uses_the_d3d11_unorm_slot_format() {
        let sdr = vk::ColorSpaceKHR::SRGB_NONLINEAR;
        let (image, dxgi) = import_format(vk::Format::B8G8R8A8_SRGB, sdr).unwrap();
        assert_eq!(image.as_raw(), vk::Format::B8G8R8A8_UNORM.as_raw());
        assert_eq!(dxgi, DXGI_FORMAT_B8G8R8A8_UNORM);
        assert!(import_format(vk::Format::A2R10G10B10_UNORM_PACK32, sdr).is_none());
    }

    #[test]
    fn fp16_is_captured_only_as_scrgb() {
        let fp16 = vk::Format::R16G16B16A16_SFLOAT;
        let (image, dxgi) =
            import_format(fp16, vk::ColorSpaceKHR::EXTENDED_SRGB_LINEAR_EXT).unwrap();
        assert_eq!(image.as_raw(), fp16.as_raw());
        assert_eq!(dxgi, DXGI_FORMAT_R16G16B16A16_FLOAT);
        assert!(import_format(fp16, vk::ColorSpaceKHR::SRGB_NONLINEAR).is_none());
    }
}
