//! Opt-in implicit Vulkan layer. Excluded processes are forwarded unchanged. In the others devices
//! and swapchains are created so that capture can start at any time; it runs only on request.
#![allow(unsafe_op_in_unsafe_fn)]

mod capture;
mod monitor;

use std::collections::HashMap;
use std::ffi::{CStr, c_char, c_void};
use std::sync::{Arc, LazyLock, Mutex, MutexGuard};

use ash::{vk, vk::Handle};
use latch_hook::{vulkan_offscreen_name, vulkan_request_name};
use windows::Win32::Foundation::{CloseHandle, HANDLE, HMODULE};
use windows::Win32::System::ProcessStatus::{
    EnumProcessModulesEx, GetModuleBaseNameW, LIST_MODULES_ALL,
};
use windows::Win32::System::Threading::{
    CreateEventW, GetCurrentProcess, OpenEventW, SYNCHRONIZATION_ACCESS_RIGHTS,
};
use windows::core::HSTRING;

const SYNCHRONIZE: u32 = 0x0010_0000;

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

struct InstanceData {
    dispatch: ash::Instance,
    next_gipa: vk::PFN_vkGetInstanceProcAddr,
    api_version: u32,
}

struct SwapchainFunctions {
    create: Option<vk::PFN_vkCreateSwapchainKHR>,
    destroy: Option<vk::PFN_vkDestroySwapchainKHR>,
    get_images: Option<vk::PFN_vkGetSwapchainImagesKHR>,
    present: Option<vk::PFN_vkQueuePresentKHR>,
}

impl SwapchainFunctions {
    unsafe fn load(device: vk::Device, gdpa: vk::PFN_vkGetDeviceProcAddr) -> Self {
        Self {
            create: std::mem::transmute(gdpa(device, c"vkCreateSwapchainKHR".as_ptr())),
            destroy: std::mem::transmute(gdpa(device, c"vkDestroySwapchainKHR".as_ptr())),
            get_images: std::mem::transmute(gdpa(device, c"vkGetSwapchainImagesKHR".as_ptr())),
            present: std::mem::transmute(gdpa(device, c"vkQueuePresentKHR".as_ptr())),
        }
    }
}

struct DeviceData {
    instance: ash::Instance,
    dispatch: ash::Device,
    next_gdpa: vk::PFN_vkGetDeviceProcAddr,
    swapchain: SwapchainFunctions,
    physical: vk::PhysicalDevice,
    surface_capabilities: Option<vk::PFN_vkGetPhysicalDeviceSurfaceCapabilitiesKHR>,
    set_loader_data: Option<capture::SetDeviceLoaderData>,
    capture: Mutex<capture::CaptureState>,
    queue_families: Vec<vk::QueueFamilyProperties>,
    default_queue_family: u32,
}

impl DeviceData {
    /// What the images of such a swapchain may be used for before they are presented.
    unsafe fn usable(&self, info: &vk::SwapchainCreateInfoKHR<'_>) -> vk::ImageUsageFlags {
        if info.flags.contains(vk::SwapchainCreateFlagsKHR::PROTECTED)
            || matches!(
                info.present_mode,
                vk::PresentModeKHR::SHARED_DEMAND_REFRESH
                    | vk::PresentModeKHR::SHARED_CONTINUOUS_REFRESH
            )
        {
            return vk::ImageUsageFlags::empty();
        }
        let Some(query) = self.surface_capabilities else {
            return vk::ImageUsageFlags::empty();
        };
        let mut capabilities = vk::SurfaceCapabilitiesKHR::default();
        if query(self.physical, info.surface, &mut capabilities) != vk::Result::SUCCESS {
            return vk::ImageUsageFlags::empty();
        }
        let mut usable = capabilities.supported_usage_flags;
        let format = self
            .instance
            .get_physical_device_format_properties(self.physical, info.image_format);
        if !format
            .optimal_tiling_features
            .contains(vk::FormatFeatureFlags::COLOR_ATTACHMENT_BLEND)
        {
            usable &= !vk::ImageUsageFlags::COLOR_ATTACHMENT;
        }
        usable
    }
}

struct QueueData {
    device: Arc<DeviceData>,
    family: u32,
    supports_transfer: bool,
}

static INSTANCES: LazyLock<Mutex<HashMap<u64, Arc<InstanceData>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));
static PHYSICAL_DEVICES: LazyLock<Mutex<HashMap<u64, Arc<InstanceData>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));
static DEVICES: LazyLock<Mutex<HashMap<u64, Arc<DeviceData>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));
static DEVICE_DISPATCH: LazyLock<Mutex<HashMap<u64, Arc<DeviceData>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));
/// In processes that may be captured, for the monitor.
static SWAPCHAINS: LazyLock<Mutex<HashMap<u64, Arc<monitor::Swapchain>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));
static QUEUES: LazyLock<Mutex<HashMap<u64, QueueData>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// Not cached: anti-cheat may be loaded between the first device and the game's real one.
pub(crate) fn check_policy() -> bool {
    let Ok(path) = std::env::current_exe() else {
        return false;
    };
    let executable = path
        .file_stem()
        .map(|stem| stem.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_default();
    if latch_shared::excluded(&executable) {
        return false;
    }
    let modules = current_modules();
    latch_shared::anti_cheat(&executable, &path, &modules).is_none()
}

/// Tells the engine that this process only uses Vulkan off screen, so that a Direct3D game gets
/// the hook. An instance without `VK_KHR_surface` can never present; a missing swapchain proves
/// nothing, a starting Vulkan game has none either.
struct Offscreen {
    /// Set by the first instance that could present and never cleared.
    can_present: bool,
    /// Raw handle of the marker event while it is published.
    marker: Option<isize>,
}

static OFFSCREEN: Mutex<Offscreen> = Mutex::new(Offscreen {
    can_present: false,
    marker: None,
});

fn update_offscreen(new_instance_can_present: bool) {
    let mut state = lock(&OFFSCREEN);
    state.can_present |= new_instance_can_present;
    // Without instances the loader may unload this DLL: the marker must not outlive its owner.
    if state.can_present || lock(&INSTANCES).is_empty() {
        if let Some(marker) = state.marker.take() {
            unsafe {
                let _ = CloseHandle(HANDLE(marker as *mut c_void));
            }
        }
    } else if state.marker.is_none() && check_policy() {
        let name = HSTRING::from(vulkan_offscreen_name(std::process::id()));
        state.marker = unsafe { CreateEventW(None, true, false, &name) }
            .ok()
            .map(|event| event.0 as isize);
    }
}

fn current_modules() -> Vec<String> {
    unsafe {
        let process = GetCurrentProcess();
        let mut handles = vec![HMODULE::default(); 1024];
        let mut needed = 0;
        if EnumProcessModulesEx(
            process,
            handles.as_mut_ptr(),
            (handles.len() * size_of::<HMODULE>()) as u32,
            &mut needed,
            LIST_MODULES_ALL,
        )
        .is_err()
        {
            return Vec::new();
        }
        let count = (needed as usize / size_of::<HMODULE>()).min(handles.len());
        handles[..count]
            .iter()
            .filter_map(|module| {
                let mut name = [0u16; 260];
                let length = GetModuleBaseNameW(process, Some(*module), &mut name) as usize;
                (length > 0).then(|| String::from_utf16_lossy(&name[..length]).to_ascii_lowercase())
            })
            .collect()
    }
}

pub(crate) fn request_exists() -> bool {
    let name = HSTRING::from(vulkan_request_name(std::process::id()));
    unsafe {
        let Ok(event) = OpenEventW(SYNCHRONIZATION_ACCESS_RIGHTS(SYNCHRONIZE), false, &name) else {
            return false;
        };
        let _ = CloseHandle(event);
        true
    }
}

#[repr(C)]
struct LayerInstanceLink {
    next: *mut LayerInstanceLink,
    next_gipa: Option<vk::PFN_vkGetInstanceProcAddr>,
    next_physical_gpa: *mut c_void,
}

#[repr(C)]
union LayerInstanceUnion {
    layer_info: *mut LayerInstanceLink,
}

#[repr(C)]
struct LayerInstanceCreateInfo {
    s_type: vk::StructureType,
    next: *const c_void,
    function: i32,
    u: LayerInstanceUnion,
}

#[repr(C)]
struct LayerDeviceLink {
    next: *mut LayerDeviceLink,
    next_gipa: Option<vk::PFN_vkGetInstanceProcAddr>,
    next_gdpa: Option<vk::PFN_vkGetDeviceProcAddr>,
}

#[repr(C)]
union LayerDeviceUnion {
    layer_info: *mut LayerDeviceLink,
    set_loader_data: Option<capture::SetDeviceLoaderData>,
}

#[repr(C)]
struct LayerDeviceCreateInfo {
    s_type: vk::StructureType,
    next: *const c_void,
    function: i32,
    u: LayerDeviceUnion,
}

#[repr(C)]
struct NegotiateLayerInterface {
    s_type: i32,
    next: *mut c_void,
    version: u32,
    gipa: Option<vk::PFN_vkGetInstanceProcAddr>,
    gdpa: Option<vk::PFN_vkGetDeviceProcAddr>,
    physical_gpa: *mut c_void,
}

unsafe fn void_function<T: Copy>(function: T) -> vk::PFN_vkVoidFunction {
    std::mem::transmute_copy(&function)
}

unsafe fn instance_link(
    info: &vk::InstanceCreateInfo<'_>,
) -> Option<&'static mut LayerInstanceCreateInfo> {
    let mut current = info.p_next as *mut LayerInstanceCreateInfo;
    while !current.is_null() {
        if (*current).s_type == vk::StructureType::LOADER_INSTANCE_CREATE_INFO
            && (*current).function == 0
        {
            return current.as_mut();
        }
        current = (*current).next as *mut LayerInstanceCreateInfo;
    }
    None
}

/// The loader's entry for `function` in the chain: 0 = next layer, 1 = `vkSetDeviceLoaderData`.
unsafe fn device_link(
    info: &vk::DeviceCreateInfo<'_>,
    function: i32,
) -> Option<&'static mut LayerDeviceCreateInfo> {
    let mut current = info.p_next as *mut LayerDeviceCreateInfo;
    while !current.is_null() {
        if (*current).s_type == vk::StructureType::LOADER_DEVICE_CREATE_INFO
            && (*current).function == function
        {
            return current.as_mut();
        }
        current = (*current).next as *mut LayerDeviceCreateInfo;
    }
    None
}

unsafe fn global_instance_function(name: &CStr) -> Option<vk::PFN_vkVoidFunction> {
    if name == c"vkGetInstanceProcAddr" {
        Some(void_function(
            vk_get_instance_proc_addr as vk::PFN_vkGetInstanceProcAddr,
        ))
    } else if name == c"vkGetDeviceProcAddr" {
        Some(void_function(
            vk_get_device_proc_addr as vk::PFN_vkGetDeviceProcAddr,
        ))
    } else if name == c"vkCreateInstance" {
        Some(void_function(
            vk_create_instance as vk::PFN_vkCreateInstance,
        ))
    } else if name == c"vkCreateDevice" {
        Some(void_function(vk_create_device as vk::PFN_vkCreateDevice))
    } else {
        None
    }
}

#[unsafe(export_name = "vkNegotiateLoaderLayerInterfaceVersion")]
unsafe extern "system" fn vk_negotiate_loader_layer_interface_version(
    interface: *mut NegotiateLayerInterface,
) -> vk::Result {
    let Some(interface) = interface.as_mut() else {
        return vk::Result::ERROR_INITIALIZATION_FAILED;
    };
    interface.version = interface.version.min(2);
    if interface.version >= 2 {
        interface.gipa = Some(vk_get_instance_proc_addr);
        interface.gdpa = Some(vk_get_device_proc_addr);
        interface.physical_gpa = std::ptr::null_mut();
    }
    vk::Result::SUCCESS
}

#[unsafe(export_name = "vkGetInstanceProcAddr")]
unsafe extern "system" fn vk_get_instance_proc_addr(
    instance: vk::Instance,
    name: *const c_char,
) -> vk::PFN_vkVoidFunction {
    let Some(name) = name.as_ref().map(|_| CStr::from_ptr(name)) else {
        return None;
    };
    if let Some(function) = global_instance_function(name) {
        return function;
    }
    if name == c"vkDestroyInstance" {
        return void_function(vk_destroy_instance as vk::PFN_vkDestroyInstance);
    }
    if name == c"vkEnumeratePhysicalDevices" {
        return void_function(vk_enumerate_physical_devices as vk::PFN_vkEnumeratePhysicalDevices);
    }
    let instances = lock(&INSTANCES);
    let Some(instance_data) = instances.get(&instance.as_raw()).cloned() else {
        return None;
    };
    drop(instances);
    std::mem::transmute((instance_data.next_gipa)(instance, name.as_ptr()))
}

#[unsafe(export_name = "vkGetDeviceProcAddr")]
unsafe extern "system" fn vk_get_device_proc_addr(
    device: vk::Device,
    name: *const c_char,
) -> vk::PFN_vkVoidFunction {
    let Some(name) = name.as_ref().map(|_| CStr::from_ptr(name)) else {
        return None;
    };
    if name == c"vkGetDeviceProcAddr" {
        return void_function(vk_get_device_proc_addr as vk::PFN_vkGetDeviceProcAddr);
    }
    macro_rules! intercept {
        ($text:literal, $function:ident, $kind:ty) => {
            if name == $text {
                return void_function($function as $kind);
            }
        };
    }
    intercept!(
        c"vkDestroyDevice",
        vk_destroy_device,
        vk::PFN_vkDestroyDevice
    );
    intercept!(
        c"vkGetDeviceQueue",
        vk_get_device_queue,
        vk::PFN_vkGetDeviceQueue
    );
    intercept!(
        c"vkGetDeviceQueue2",
        vk_get_device_queue2,
        vk::PFN_vkGetDeviceQueue2
    );
    intercept!(
        c"vkCreateSwapchainKHR",
        vk_create_swapchain,
        vk::PFN_vkCreateSwapchainKHR
    );
    intercept!(
        c"vkDestroySwapchainKHR",
        vk_destroy_swapchain,
        vk::PFN_vkDestroySwapchainKHR
    );
    intercept!(
        c"vkQueuePresentKHR",
        vk_queue_present,
        vk::PFN_vkQueuePresentKHR
    );
    let devices = lock(&DEVICES);
    let Some(device_data) = devices.get(&device.as_raw()).cloned() else {
        return None;
    };
    drop(devices);
    std::mem::transmute((device_data.next_gdpa)(device, name.as_ptr()))
}

#[unsafe(export_name = "vkCreateInstance")]
unsafe extern "system" fn vk_create_instance(
    create_info: *const vk::InstanceCreateInfo<'_>,
    allocator: *const vk::AllocationCallbacks<'_>,
    output: *mut vk::Instance,
) -> vk::Result {
    let (Some(info), Some(output)) = (create_info.as_ref(), output.as_mut()) else {
        return vk::Result::ERROR_INITIALIZATION_FAILED;
    };
    let Some(chain) = instance_link(info) else {
        return vk::Result::ERROR_INITIALIZATION_FAILED;
    };
    let link = &mut *chain.u.layer_info;
    let Some(next_gipa) = link.next_gipa else {
        return vk::Result::ERROR_INITIALIZATION_FAILED;
    };
    chain.u.layer_info = link.next;
    let Some(create) = std::mem::transmute::<_, Option<vk::PFN_vkCreateInstance>>(next_gipa(
        vk::Instance::null(),
        c"vkCreateInstance".as_ptr(),
    )) else {
        return vk::Result::ERROR_INITIALIZATION_FAILED;
    };
    // Every way to present, windowed or direct to display, depends on VK_KHR_surface. Withdraw the
    // marker before the instance exists, so the engine never sees it beside one that can present.
    let can_present = slice(
        info.pp_enabled_extension_names,
        info.enabled_extension_count,
    )
    .iter()
    .any(|name| !name.is_null() && CStr::from_ptr(*name) == ash::khr::surface::NAME);
    if can_present {
        update_offscreen(true);
    }
    let result = create(info, allocator, output);
    if result != vk::Result::SUCCESS {
        return result;
    }
    let instance = *output;
    let dispatch = ash::Instance::load_with(
        |name| std::mem::transmute(next_gipa(instance, name.as_ptr())),
        instance,
    );
    let api_version = info
        .p_application_info
        .as_ref()
        .map_or(vk::API_VERSION_1_0, |application| application.api_version);
    lock(&INSTANCES).insert(
        instance.as_raw(),
        Arc::new(InstanceData {
            dispatch,
            next_gipa,
            api_version,
        }),
    );
    update_offscreen(can_present);
    result
}

#[unsafe(export_name = "vkEnumeratePhysicalDevices")]
unsafe extern "system" fn vk_enumerate_physical_devices(
    instance: vk::Instance,
    count: *mut u32,
    physical_devices: *mut vk::PhysicalDevice,
) -> vk::Result {
    let Some(instance_data) = lock(&INSTANCES).get(&instance.as_raw()).cloned() else {
        return vk::Result::ERROR_INITIALIZATION_FAILED;
    };
    let result = (instance_data.dispatch.fp_v1_0().enumerate_physical_devices)(
        instance,
        count,
        physical_devices,
    );
    if result == vk::Result::SUCCESS || result == vk::Result::INCOMPLETE {
        let written = unsafe { *count } as usize;
        if !physical_devices.is_null() {
            let physical = unsafe { std::slice::from_raw_parts(physical_devices, written) };
            let mut known = lock(&PHYSICAL_DEVICES);
            for physical in physical {
                known.insert(physical.as_raw(), instance_data.clone());
            }
        }
    }
    result
}

#[unsafe(export_name = "vkDestroyInstance")]
unsafe extern "system" fn vk_destroy_instance(
    instance: vk::Instance,
    allocator: *const vk::AllocationCallbacks<'_>,
) {
    let instance_data = lock(&INSTANCES).remove(&instance.as_raw());
    lock(&PHYSICAL_DEVICES).retain(|_, data| data.dispatch.handle() != instance);
    update_offscreen(false);
    if let Some(instance_data) = instance_data {
        unsafe {
            (instance_data.dispatch.fp_v1_0().destroy_instance)(instance, allocator);
        }
    }
}

#[unsafe(export_name = "vkCreateDevice")]
unsafe extern "system" fn vk_create_device(
    physical: vk::PhysicalDevice,
    create_info: *const vk::DeviceCreateInfo<'_>,
    allocator: *const vk::AllocationCallbacks<'_>,
    output: *mut vk::Device,
) -> vk::Result {
    let (Some(info), Some(output)) = (create_info.as_ref(), output.as_mut()) else {
        return vk::Result::ERROR_INITIALIZATION_FAILED;
    };
    let Some(instance) = instance_of(physical) else {
        return vk::Result::ERROR_INITIALIZATION_FAILED;
    };
    let Some(chain) = device_link(info, 0) else {
        return vk::Result::ERROR_INITIALIZATION_FAILED;
    };
    let link = &mut *chain.u.layer_info;
    let (Some(next_gipa), Some(next_gdpa)) = (link.next_gipa, link.next_gdpa) else {
        return vk::Result::ERROR_INITIALIZATION_FAILED;
    };
    let next_link = link.next;
    chain.u.layer_info = next_link;
    let Some(create) = std::mem::transmute::<_, Option<vk::PFN_vkCreateDevice>>(next_gipa(
        instance.dispatch.handle(),
        c"vkCreateDevice".as_ptr(),
    )) else {
        return vk::Result::ERROR_INITIALIZATION_FAILED;
    };

    let debug = std::env::var_os("LATCH_VK_DEBUG").is_some();
    if debug {
        eprintln!("latch-vk-layer: create device enter");
    }
    let eligible = check_policy();
    let extensions = if eligible {
        capture::interop_extensions(&instance.dispatch, physical, instance.api_version)
    } else {
        Err(0)
    };
    let mut interop = extensions.map(|_| ());
    let original = slice(
        info.pp_enabled_extension_names,
        info.enabled_extension_count,
    );
    let mut extension_names = original.to_vec();
    for extension in extensions.iter().flatten() {
        let exists = original
            .iter()
            .any(|name| !name.is_null() && CStr::from_ptr(*name) == *extension);
        if !exists {
            extension_names.push(extension.as_ptr());
        }
    }
    let mut modified = *info;
    modified.enabled_extension_count = extension_names.len() as u32;
    modified.pp_enabled_extension_names = extension_names.as_ptr();
    let added = extension_names.len() > original.len();
    let mut result = create(
        physical,
        if added { &modified } else { info },
        allocator,
        output,
    );
    if added && result != vk::Result::SUCCESS {
        // Never break the game for the sake of capture. The layers below advanced the chain.
        interop = Err(14);
        chain.u.layer_info = next_link;
        result = create(physical, info, allocator, output);
    }
    if result != vk::Result::SUCCESS {
        return result;
    }
    if debug {
        eprintln!(
            "latch-vk-layer: downstream device result={}",
            result.as_raw()
        );
    }
    let device = *output;
    let dispatch = ash::Device::load_with(
        |name| std::mem::transmute(next_gdpa(device, name.as_ptr())),
        device,
    );
    if debug {
        eprintln!("latch-vk-layer: device table loaded");
    }
    let swapchain = SwapchainFunctions::load(device, next_gdpa);
    if debug {
        eprintln!("latch-vk-layer: swapchain table loaded");
    }
    let queue_families = instance
        .dispatch
        .get_physical_device_queue_family_properties(physical);
    if debug {
        eprintln!("latch-vk-layer: queue families loaded");
    }
    let queues = slice(info.p_queue_create_infos, info.queue_create_info_count);
    let default_queue_family = queues
        .iter()
        .map(|queue| queue.queue_family_index)
        .find(|family| {
            queue_families
                .get(*family as usize)
                .is_some_and(|properties| {
                    properties.queue_flags.intersects(
                        vk::QueueFlags::TRANSFER
                            | vk::QueueFlags::GRAPHICS
                            | vk::QueueFlags::COMPUTE,
                    )
                })
        })
        .unwrap_or(0);
    if debug {
        eprintln!("latch-vk-layer: before capture state");
    }
    let set_loader_data = device_link(info, 1).and_then(|entry| entry.u.set_loader_data);
    let data = Arc::new(DeviceData {
        instance: instance.dispatch.clone(),
        dispatch: dispatch.clone(),
        next_gdpa,
        swapchain,
        physical,
        surface_capabilities: std::mem::transmute((instance.next_gipa)(
            instance.dispatch.handle(),
            c"vkGetPhysicalDeviceSurfaceCapabilitiesKHR".as_ptr(),
        )),
        set_loader_data,
        capture: Mutex::new(capture::CaptureState::new(
            instance.dispatch.clone(),
            physical,
            eligible,
            interop,
            next_gdpa,
            set_loader_data,
        )),
        queue_families,
        default_queue_family,
    });
    if debug {
        eprintln!("latch-vk-layer: capture state loaded");
    }
    lock(&DEVICES).insert(device.as_raw(), data.clone());
    if debug {
        eprintln!("latch-vk-layer: device map loaded");
    }
    lock(&DEVICE_DISPATCH).insert(dispatch_key(device.as_raw()), data);
    if debug {
        eprintln!("latch-vk-layer: dispatch map loaded");
    }
    result
}

unsafe fn dispatch_key(handle: u64) -> u64 {
    *(handle as *const u64)
}

pub(crate) unsafe fn slice<'a, T>(pointer: *const T, count: u32) -> &'a [T] {
    if pointer.is_null() || count == 0 {
        &[]
    } else {
        std::slice::from_raw_parts(pointer, count as usize)
    }
}

/// The instance a physical device belongs to. Devices from `vkEnumeratePhysicalDeviceGroups` were
/// never seen by `vk_enumerate_physical_devices`; the loader gives them their instance's dispatch
/// pointer, so match on that.
fn instance_of(physical: vk::PhysicalDevice) -> Option<Arc<InstanceData>> {
    if let Some(instance) = lock(&PHYSICAL_DEVICES).get(&physical.as_raw()).cloned() {
        return Some(instance);
    }
    let key = unsafe { dispatch_key(physical.as_raw()) };
    let instance = lock(&INSTANCES)
        .iter()
        .find(|(raw, _)| unsafe { dispatch_key(**raw) } == key)
        .map(|(_, instance)| instance.clone())?;
    if std::env::var_os("LATCH_VK_DEBUG").is_some() {
        eprintln!("latch-vk-layer: physical device matched its instance by dispatch pointer");
    }
    lock(&PHYSICAL_DEVICES).insert(physical.as_raw(), instance.clone());
    Some(instance)
}

#[unsafe(export_name = "vkDestroyDevice")]
unsafe extern "system" fn vk_destroy_device(
    device: vk::Device,
    allocator: *const vk::AllocationCallbacks<'_>,
) {
    let data = lock(&DEVICES).remove(&device.as_raw());
    lock(&DEVICE_DISPATCH).remove(&dispatch_key(device.as_raw()));
    lock(&QUEUES).retain(|_, queue| queue.device.dispatch.handle() != device);
    if let Some(data) = data {
        lock(&data.capture).shutdown(&data.dispatch);
        monitor::device_destroyed(&data.dispatch);
        (data.dispatch.fp_v1_0().destroy_device)(device, allocator);
    }
}

#[unsafe(export_name = "vkGetDeviceQueue")]
unsafe extern "system" fn vk_get_device_queue(
    device: vk::Device,
    family: u32,
    index: u32,
    output: *mut vk::Queue,
) {
    let Some(data) = lock(&DEVICES).get(&device.as_raw()).cloned() else {
        return;
    };
    (data.dispatch.fp_v1_0().get_device_queue)(device, family, index, output);
    if let Some(queue) = output.as_ref().filter(|queue| **queue != vk::Queue::null()) {
        remember_queue(data, *queue, family);
    }
}

#[unsafe(export_name = "vkGetDeviceQueue2")]
unsafe extern "system" fn vk_get_device_queue2(
    device: vk::Device,
    info: *const vk::DeviceQueueInfo2<'_>,
    output: *mut vk::Queue,
) {
    let Some(data) = lock(&DEVICES).get(&device.as_raw()).cloned() else {
        return;
    };
    let get = std::mem::transmute::<_, Option<vk::PFN_vkGetDeviceQueue2>>((data.next_gdpa)(
        device,
        c"vkGetDeviceQueue2".as_ptr(),
    ));
    if let Some(get) = get {
        get(device, info, output);
        if let (Some(info), Some(queue)) = (info.as_ref(), output.as_ref()) {
            if *queue != vk::Queue::null() {
                remember_queue(data, *queue, info.queue_family_index);
            }
        }
    }
}

fn remember_queue(data: Arc<DeviceData>, queue: vk::Queue, family: u32) {
    let supports_transfer = data
        .queue_families
        .get(family as usize)
        .is_some_and(|properties| {
            properties.queue_flags.intersects(
                vk::QueueFlags::TRANSFER | vk::QueueFlags::GRAPHICS | vk::QueueFlags::COMPUTE,
            )
        });
    lock(&QUEUES).insert(
        queue.as_raw(),
        QueueData {
            device: data,
            family,
            supports_transfer,
        },
    );
}

#[unsafe(export_name = "vkCreateSwapchainKHR")]
unsafe extern "system" fn vk_create_swapchain(
    device: vk::Device,
    info: *const vk::SwapchainCreateInfoKHR<'_>,
    allocator: *const vk::AllocationCallbacks<'_>,
    output: *mut vk::SwapchainKHR,
) -> vk::Result {
    let (Some(info), Some(output), Some(data)) = (
        info.as_ref(),
        output.as_mut(),
        lock(&DEVICES).get(&device.as_raw()).cloned(),
    ) else {
        return vk::Result::ERROR_INITIALIZATION_FAILED;
    };
    let Some(create) = data.swapchain.create else {
        return vk::Result::ERROR_INITIALIZATION_FAILED;
    };
    let allowed = check_policy();
    let usable = if allowed {
        data.usable(info)
    } else {
        vk::ImageUsageFlags::empty()
    };
    let mut copyable =
        lock(&data.capture).capture_capable() && usable.contains(vk::ImageUsageFlags::TRANSFER_SRC);
    let mut wanted = usable & vk::ImageUsageFlags::COLOR_ATTACHMENT;
    if copyable {
        wanted |= vk::ImageUsageFlags::TRANSFER_SRC;
    }
    let mut usage = info.image_usage | wanted;
    let added = usage != info.image_usage;
    let mut modified = *info;
    // shortcut: imageless framebuffers on swapchain images keep the usage the game declared, which
    // only validation layers object to; patch vkCreateFramebuffer (as OBS does) if a driver does.
    modified.image_usage = usage;
    let mut result = create(
        device,
        if added { &modified } else { info },
        allocator,
        output,
    );
    if added && result != vk::Result::SUCCESS {
        // Never break the game for the sake of capture. The failed call has retired the old
        // swapchain, which must not be named again.
        copyable &= info.image_usage.contains(vk::ImageUsageFlags::TRANSFER_SRC);
        usage = info.image_usage;
        let mut original = *info;
        original.old_swapchain = vk::SwapchainKHR::null();
        result = create(device, &original, allocator, output);
    }
    if result == vk::Result::SUCCESS {
        if allowed {
            latch_hook::create_frame_ring();
            let drawable = usable.contains(vk::ImageUsageFlags::COLOR_ATTACHMENT)
                && usage.contains(vk::ImageUsageFlags::COLOR_ATTACHMENT);
            let swapchain = monitor::Swapchain::new(&data, *output, info, drawable);
            lock(&SWAPCHAINS).insert(output.as_raw(), Arc::new(swapchain));
            latch_hook::swapchain_gone(info.old_swapchain.as_raw());
            if drawable {
                monitor::start();
            }
        }
        if let Some(get_images) = data.swapchain.get_images {
            lock(&data.capture).create_swapchain(
                &data.dispatch,
                *output,
                info,
                get_images,
                copyable,
            );
        }
    }
    result
}

#[unsafe(export_name = "vkDestroySwapchainKHR")]
unsafe extern "system" fn vk_destroy_swapchain(
    device: vk::Device,
    swapchain: vk::SwapchainKHR,
    allocator: *const vk::AllocationCallbacks<'_>,
) {
    let Some(data) = lock(&DEVICES).get(&device.as_raw()).cloned() else {
        return;
    };
    let known = lock(&SWAPCHAINS).remove(&swapchain.as_raw());
    latch_hook::swapchain_gone(swapchain.as_raw());
    if let Some(known) = &known {
        known.before_destroy(&data.dispatch);
    }
    lock(&data.capture).destroy_swapchain(&data.dispatch, swapchain);
    if let Some(destroy) = data.swapchain.destroy {
        destroy(device, swapchain, allocator);
    }
    if let Some(known) = known {
        known.after_destroy(&data.dispatch);
    }
}

fn describe(swapchain: vk::SwapchainKHR) -> latch_hook::Presenter {
    let extent = lock(&SWAPCHAINS)
        .get(&swapchain.as_raw())
        .map(|swapchain| swapchain.extent)
        .unwrap_or_default();
    latch_hook::Presenter {
        api: latch_hook::API_VULKAN,
        width: extent.width,
        height: extent.height,
    }
}

#[unsafe(export_name = "vkQueuePresentKHR")]
unsafe extern "system" fn vk_queue_present(
    queue: vk::Queue,
    info: *const vk::PresentInfoKHR<'_>,
) -> vk::Result {
    let Some(info) = info.as_ref() else {
        return vk::Result::ERROR_INITIALIZATION_FAILED;
    };
    let mut main = None;
    if latch_hook::wanted_ring().is_some() || latch_hook::monitor::active() {
        let now = latch_hook::qpc_100ns();
        let swapchains = slice(info.p_swapchains, info.swapchain_count);
        for (position, swapchain) in swapchains.iter().enumerate() {
            if latch_hook::frame_presented(swapchain.as_raw(), now, || describe(*swapchain)) {
                main = Some(position);
            }
        }
    }
    let queue_data = lock(&QUEUES).get(&queue.as_raw()).map(|queue| QueueData {
        device: queue.device.clone(),
        family: queue.family,
        supports_transfer: queue.supports_transfer,
    });
    let queue_data = queue_data.or_else(|| {
        let device = lock(&DEVICE_DISPATCH)
            .get(&dispatch_key(queue.as_raw()))
            .cloned()?;
        Some(QueueData {
            family: device.default_queue_family,
            device,
            supports_transfer: true,
        })
    });
    let Some(queue_data) = queue_data else {
        return vk::Result::ERROR_INITIALIZATION_FAILED;
    };
    let data = queue_data.device;
    let signal = if queue_data.supports_transfer {
        lock(&data.capture).present(&data.dispatch, queue, queue_data.family, info)
    } else {
        None
    };
    let captured = signal.as_slice();
    let waits = if captured.is_empty() {
        slice(info.p_wait_semaphores, info.wait_semaphore_count)
    } else {
        captured
    };
    let drawn = monitor::present(&data, queue, queue_data.family, info, main, waits);
    if let Some(signal) = drawn.or(signal) {
        let signals = [signal];
        let mut modified = *info;
        modified.wait_semaphore_count = 1;
        modified.p_wait_semaphores = signals.as_ptr();
        data.swapchain.present.expect("present function loaded")(queue, &modified)
    } else {
        data.swapchain.present.expect("present function loaded")(queue, info)
    }
}
