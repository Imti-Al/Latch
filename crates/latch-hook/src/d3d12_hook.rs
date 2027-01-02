//! Native Direct3D 12 capture through D3D11On12.
//!
//! A DIRECT-queue `ExecuteCommandLists` detour remembers the submitting queues, the swapchain tells
//! which of them presents it. The DXGI
//! Present path wraps the current back buffer on an 11On12 device made with that queue, then uses
//! the same keyed-mutex slots and publication order as the D3D11 producer. Wrapped back buffers
//! are cached by index and released before either ResizeBuffers entry point.
//!
//! Dummy-swapchain vtable discovery and the ExecuteCommandLists detour are adapted from
//! veeenu/hudhook `src/hooks/dx12.rs` (https://github.com/veeenu/hudhook), MIT License:
//! Copyright (c) 2020-2024 Andrea Venuta.
//! Permission is hereby granted, free of charge, to any person obtaining a copy of this software
//! and associated documentation files (the "Software"), to deal in the Software without
//! restriction, including without limitation the rights to use, copy, modify, merge, publish,
//! distribute, sublicense, and/or sell copies of the Software, and to permit persons to whom the
//! Software is furnished to do so, subject to the following conditions: the above copyright
//! notice and this permission notice shall be included in all copies or substantial portions of
//! the Software. THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
//! IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY, FITNESS FOR A
//! PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE AUTHORS OR COPYRIGHT HOLDERS BE
//! LIABLE FOR ANY CLAIM, DAMAGES OR OTHER LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR
//! OTHERWISE, ARISING FROM, OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS
//! IN THE SOFTWARE.
#![allow(unsafe_op_in_unsafe_fn)]

use std::ffi::c_void;
use std::sync::atomic::{AtomicPtr, AtomicUsize, Ordering};
use std::sync::{Mutex, OnceLock};

use minhook::MinHook;
use windows::Win32::Foundation::{
    CloseHandle, E_FAIL, E_NOINTERFACE, HANDLE, HINSTANCE, HWND, WAIT_OBJECT_0,
};
use windows::Win32::Graphics::Direct3D::{D3D_FEATURE_LEVEL, D3D_FEATURE_LEVEL_11_0};
use windows::Win32::Graphics::Direct3D11::{ID3D11Device, ID3D11DeviceContext, ID3D11Resource};
use windows::Win32::Graphics::Direct3D11on12::{D3D11_RESOURCE_FLAGS, ID3D11On12Device};
use windows::Win32::Graphics::Direct3D12::{
    D3D12_COMMAND_LIST_TYPE_DIRECT, D3D12_COMMAND_QUEUE_DESC, D3D12_COMMAND_QUEUE_FLAG_NONE,
    D3D12_FENCE_FLAG_NONE, D3D12_RESOURCE_STATE_PRESENT, ID3D12CommandQueue, ID3D12Device,
    ID3D12Fence, ID3D12Resource,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC,
};
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory2, DXGI_CREATE_FACTORY_FLAGS, DXGI_ERROR_DEVICE_HUNG,
    DXGI_ERROR_DEVICE_REMOVED, DXGI_ERROR_DEVICE_RESET, DXGI_ERROR_DRIVER_INTERNAL_ERROR,
    DXGI_SWAP_CHAIN_DESC1, DXGI_SWAP_EFFECT_FLIP_DISCARD, DXGI_SWAP_EFFECT_FLIP_SEQUENTIAL,
    DXGI_USAGE_RENDER_TARGET_OUTPUT, IDXGIFactory4, IDXGISwapChain, IDXGISwapChain3,
};
use windows::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress, LoadLibraryW};
use windows::Win32::System::Memory::{MEMORY_BASIC_INFORMATION, VirtualQuery};
use windows::Win32::System::Threading::{CreateEventW, INFINITE, SetEvent, WaitForSingleObject};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, RegisterClassW, WINDOW_EX_STYLE, WNDCLASSW,
    WS_OVERLAPPEDWINDOW,
};
use windows::core::{GUID, HRESULT, IUnknown, Interface, s, w};

use crate::d3d11_hook::{
    MAX_SLOT_TIMEOUTS, PERF_CAPTURED, PERF_LOCK_BUSY, PERF_NO_SLOT, PerfSample, RETRY_100NS,
    SharedControl, qpc_100ns, shareable_format,
};
use crate::{FREE, ProducerSharedTexture, READY, SlotState, WAIT_TIMEOUT_CODE, acquire, release};

type ExecuteCommandListsFn = unsafe extern "system" fn(*mut c_void, u32, *const *mut c_void);
type CreateDevice12Fn = unsafe extern "system" fn(
    *mut c_void,
    D3D_FEATURE_LEVEL,
    *const GUID,
    *mut Option<ID3D12Device>,
) -> HRESULT;
#[allow(clippy::type_complexity)]
type CreateDevice11On12Fn = unsafe extern "system" fn(
    *mut c_void,
    u32,
    *const D3D_FEATURE_LEVEL,
    u32,
    *mut Option<IUnknown>,
    u32,
    u32,
    *mut Option<ID3D11Device>,
    *mut Option<ID3D11DeviceContext>,
    *mut D3D_FEATURE_LEVEL,
) -> HRESULT;
type ResizeBuffersFn =
    unsafe extern "system" fn(*mut c_void, u32, u32, u32, DXGI_FORMAT, u32) -> HRESULT;
type ResizeBuffers1Fn = unsafe extern "system" fn(
    *mut c_void,
    u32,
    u32,
    u32,
    DXGI_FORMAT,
    u32,
    *const u32,
    *const *mut c_void,
) -> HRESULT;

static ORIGINAL_EXECUTE: AtomicPtr<c_void> = AtomicPtr::new(std::ptr::null_mut());
static ORIGINAL_RESIZE: AtomicPtr<c_void> = AtomicPtr::new(std::ptr::null_mut());
static ORIGINAL_RESIZE1: AtomicPtr<c_void> = AtomicPtr::new(std::ptr::null_mut());

struct LastQueue {
    device: ID3D12Device,
    queue: ID3D12CommandQueue,
    /// Tells `watch` of the device's loss. It refers to the device, so it lives no longer than this.
    watched: Option<ID3D12Fence>,
}

static LAST_QUEUE: Mutex<Option<LastQueue>> = Mutex::new(None);

/// Wakes `watch`: there is another device, or the watched one is lost.
static DEVICE_EVENT: AtomicPtr<c_void> = AtomicPtr::new(std::ptr::null_mut());

/// Addresses of the DIRECT queues that have run commands. Only to compare: they may be gone.
static SEEN: [AtomicUsize; 16] = [const { AtomicUsize::new(0) }; 16];
/// How many were ever added; beyond the room the oldest go.
static SEEN_COUNT: AtomicUsize = AtomicUsize::new(0);

/// A swapchain for whose buffers `ResizeBuffers1` named other queues than the one it was made with,
/// and that one.
static OTHER_QUEUES: Mutex<Option<(usize, usize)>> = Mutex::new(None);

/// Where DXGI's swapchain object keeps the queue it was made with, found in two throwaway ones.
struct QueuePlace {
    /// Of the class it is true for.
    vtable: usize,
    offset: usize,
}

static QUEUE_PLACE: OnceLock<QueuePlace> = OnceLock::new();
/// How much of the object is searched.
const SWAPCHAIN_BYTES: usize = 1024;
static HOOK: Mutex<Hook> = Mutex::new(Hook { capture: None });

struct Hook {
    capture: Option<Capture>,
}

// Only touched under HOOK's mutex from the game's Present/ResizeBuffers threads.
unsafe impl Send for Hook {}

struct Capture {
    swapchain: usize,
    device12: ID3D12Device,
    #[allow(dead_code)] // Owns the D3D11 device for as long as its context and wrapped resources.
    device11: ID3D11Device,
    on12: ID3D11On12Device,
    context: ID3D11DeviceContext,
    queue: ID3D12CommandQueue,
    slots: [ProducerSharedTexture; 2],
    wrapped: Vec<Option<Wrapped>>,
    width: u32,
    height: u32,
    source_format: DXGI_FORMAT,
    last_capture: i64,
    timeouts: [u8; 2],
    last_use: [i64; 2],
}

struct Wrapped {
    source: ID3D12Resource,
    resource: ID3D11Resource,
}

/// Installs only the D3D12-specific detours. The caller enables all MinHook hooks at once.
/// Failure is non-fatal to D3D11 capture; a D3D12 process will time out and use WGC instead.
pub(crate) unsafe fn install() -> Result<(), String> {
    let (execute, resize, resize1) = d3d12_entry_points()?;
    MinHook::create_hook(execute, execute_command_lists_detour as *mut c_void)
        .map(|original| ORIGINAL_EXECUTE.store(original, Ordering::Release))
        .map_err(|error| format!("ExecuteCommandLists hook: {error:?}"))?;
    MinHook::create_hook(resize, resize_buffers_detour as *mut c_void)
        .map(|original| ORIGINAL_RESIZE.store(original, Ordering::Release))
        .map_err(|error| format!("ResizeBuffers hook: {error:?}"))?;
    MinHook::create_hook(resize1, resize_buffers1_detour as *mut c_void)
        .map(|original| ORIGINAL_RESIZE1.store(original, Ordering::Release))
        .map_err(|error| format!("ResizeBuffers1 hook: {error:?}"))?;
    start_watch();
    Ok(())
}

/// Without it a lost device is only noticed when the game presents or resizes.
unsafe fn start_watch() {
    let Ok(event) = CreateEventW(None, false, false, None) else {
        return;
    };
    let raw = event.0 as usize;
    let started = std::thread::Builder::new()
        .name("latch-device".into())
        .spawn(move || watch(HANDLE(raw as *mut c_void)))
        .is_ok();
    if started {
        DEVICE_EVENT.store(event.0, Ordering::Release);
    } else {
        let _ = CloseHandle(event);
    }
}

/// Sleeps until the game uses another device or loses the one it has: all fences of a lost device go
/// to `UINT64_MAX`.
unsafe fn watch(event: HANDLE) {
    while WaitForSingleObject(event, INFINITE) == WAIT_OBJECT_0 {
        let lost = LAST_QUEUE.lock().is_ok_and(|mut last| {
            let Some(last) = last.as_mut() else {
                return false;
            };
            if last.watched.is_none() {
                last.watched = last
                    .device
                    .CreateFence(0, D3D12_FENCE_FLAG_NONE)
                    .ok()
                    .filter(|fence: &ID3D12Fence| {
                        fence.SetEventOnCompletion(u64::MAX, event).is_ok()
                    });
            }
            last.device.GetDeviceRemovedReason().is_err()
        });
        if lost {
            device_lost();
        }
    }
}

/// hudhook's throwaway D3D12 swapchain pattern: no game objects are retained during discovery.
unsafe fn d3d12_entry_points() -> Result<(*mut c_void, *mut c_void, *mut c_void), String> {
    let class = w!("LatchHookDummy12");
    let instance = GetModuleHandleW(None).map_err(|error| error.to_string())?;
    RegisterClassW(&WNDCLASSW {
        lpfnWndProc: Some(dummy_window_proc),
        hInstance: HINSTANCE(instance.0),
        lpszClassName: class,
        ..Default::default()
    });
    let window = CreateWindowExW(
        WINDOW_EX_STYLE::default(),
        class,
        w!(""),
        WS_OVERLAPPEDWINDOW,
        0,
        0,
        64,
        64,
        None,
        None,
        Some(HINSTANCE(instance.0)),
        None,
    )
    .map_err(|error| error.to_string())?;
    let result = (|| {
        let factory: IDXGIFactory4 =
            CreateDXGIFactory2(DXGI_CREATE_FACTORY_FLAGS(0)).map_err(|error| error.to_string())?;
        let mut device = None;
        let d3d12 = LoadLibraryW(w!("d3d12.dll")).map_err(|error| error.to_string())?;
        let create =
            GetProcAddress(d3d12, s!("D3D12CreateDevice")).ok_or("D3D12CreateDevice not found")?;
        let create = std::mem::transmute::<_, CreateDevice12Fn>(create);
        create(
            std::ptr::null_mut(),
            D3D_FEATURE_LEVEL_11_0,
            &ID3D12Device::IID,
            &mut device,
        )
        .ok()
        .map_err(|error| error.to_string())?;
        let device: ID3D12Device = device.ok_or_else(|| "no dummy D3D12 device".to_owned())?;
        let queue: ID3D12CommandQueue = device
            .CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC {
                Type: D3D12_COMMAND_LIST_TYPE_DIRECT,
                Priority: 0,
                Flags: D3D12_COMMAND_QUEUE_FLAG_NONE,
                NodeMask: 0,
            })
            .map_err(|error| error.to_string())?;
        let swapchain: IDXGISwapChain3 = factory
            .CreateSwapChainForHwnd(
                &queue,
                window,
                &DXGI_SWAP_CHAIN_DESC1 {
                    Width: 64,
                    Height: 64,
                    Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                    SampleDesc: DXGI_SAMPLE_DESC {
                        Count: 1,
                        Quality: 0,
                    },
                    BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
                    BufferCount: 2,
                    SwapEffect: DXGI_SWAP_EFFECT_FLIP_DISCARD,
                    ..Default::default()
                },
                None,
                None,
            )
            .and_then(|swapchain| swapchain.cast())
            .map_err(|error| error.to_string())?;
        let base: IDXGISwapChain = swapchain.cast().map_err(|error| error.to_string())?;
        // Optional: without it a game with several queues gets no picture.
        if let Ok(place) = queue_place(&factory, &device, &base, &queue) {
            let _ = QUEUE_PLACE.set(place);
        }
        Ok((
            Interface::vtable(&queue).ExecuteCommandLists as *mut c_void,
            Interface::vtable(&base).ResizeBuffers as *mut c_void,
            Interface::vtable(&swapchain).ResizeBuffers1 as *mut c_void,
        ))
    })();
    let _ = DestroyWindow(window);
    result
}

/// Compares with a second swapchain on another queue, so that no chance match counts.
unsafe fn queue_place(
    factory: &IDXGIFactory4,
    device: &ID3D12Device,
    swapchain: &IDXGISwapChain,
    queue: &ID3D12CommandQueue,
) -> windows::core::Result<QueuePlace> {
    let other_queue: ID3D12CommandQueue = device.CreateCommandQueue(&queue.GetDesc())?;
    // Needs no window.
    let other: IDXGISwapChain = factory
        .CreateSwapChainForComposition(
            &other_queue,
            &DXGI_SWAP_CHAIN_DESC1 {
                Width: 64,
                Height: 64,
                Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
                BufferCount: 2,
                SwapEffect: DXGI_SWAP_EFFECT_FLIP_SEQUENTIAL,
                ..Default::default()
            },
            None,
        )?
        .cast()?;
    let words = [swapchain, &other].map(|swapchain| swapchain.as_raw().cast::<usize>());
    let queues = [queue, &other_queue].map(|queue| queue.as_raw() as usize);
    let vtable = words[0].read();
    let bytes = words.map(|words| readable(words.cast())).into_iter().min();
    let count = bytes.unwrap_or(0).min(SWAPCHAIN_BYTES) / size_of::<usize>();
    (1..count)
        .find(|&offset| words.map(|words| words.add(offset).read()) == queues)
        .filter(|_| words[1].read() == vtable)
        .map(|offset| QueuePlace { vtable, offset })
        .ok_or_else(|| E_FAIL.into())
}

/// Bytes from here to the end of the memory region.
unsafe fn readable(place: *const c_void) -> usize {
    let mut region = MEMORY_BASIC_INFORMATION::default();
    if VirtualQuery(Some(place), &mut region, size_of_val(&region)) == 0 {
        return 0;
    }
    region.BaseAddress as usize + region.RegionSize - place as usize
}

unsafe extern "system" fn dummy_window_proc(
    window: HWND,
    message: u32,
    wparam: windows::Win32::Foundation::WPARAM,
    lparam: windows::Win32::Foundation::LPARAM,
) -> windows::Win32::Foundation::LRESULT {
    DefWindowProcW(window, message, wparam, lparam)
}

unsafe extern "system" fn execute_command_lists_detour(
    this: *mut c_void,
    count: u32,
    lists: *const *mut c_void,
) {
    if let Some(queue) = ID3D12CommandQueue::from_raw_borrowed(&this)
        && queue.GetDesc().Type == D3D12_COMMAND_LIST_TYPE_DIRECT
    {
        if !seen(this as usize) {
            let next = SEEN_COUNT.fetch_add(1, Ordering::Relaxed);
            SEEN[next % SEEN.len()].store(this as usize, Ordering::Release);
        }
        remember(queue);
    }
    let original = ORIGINAL_EXECUTE.load(Ordering::Acquire);
    std::mem::transmute::<*mut c_void, ExecuteCommandListsFn>(original)(this, count, lists);
}

unsafe fn remember(queue: &ID3D12CommandQueue) {
    let mut device: Option<ID3D12Device> = None;
    if let Ok(mut last) = LAST_QUEUE.try_lock()
        && !last
            .as_ref()
            .is_some_and(|last| last.queue.as_raw() == queue.as_raw())
        && queue.GetDevice(&mut device).is_ok()
        // See `device_lost`.
        && let Some(device) = device.filter(|device| device.GetDeviceRemovedReason().is_ok())
    {
        let same = last
            .take()
            .filter(|last| last.device.as_raw() == device.as_raw());
        let event = DEVICE_EVENT.load(Ordering::Acquire);
        if same.is_none() && !event.is_null() {
            let _ = SetEvent(HANDLE(event));
        }
        *last = Some(LastQueue {
            device,
            queue: queue.clone(),
            watched: same.and_then(|last| last.watched),
        });
    }
}

unsafe extern "system" fn resize_buffers_detour(
    this: *mut c_void,
    count: u32,
    width: u32,
    height: u32,
    format: DXGI_FORMAT,
    flags: u32,
) -> HRESULT {
    before_resize(this);
    let original = ORIGINAL_RESIZE.load(Ordering::Acquire);
    let result = std::mem::transmute::<*mut c_void, ResizeBuffersFn>(original)(
        this, count, width, height, format, flags,
    );
    after_call(result);
    result
}

unsafe extern "system" fn resize_buffers1_detour(
    this: *mut c_void,
    count: u32,
    width: u32,
    height: u32,
    format: DXGI_FORMAT,
    flags: u32,
    node_masks: *const u32,
    queues: *const *mut c_void,
) -> HRESULT {
    before_resize(this);
    let original = ORIGINAL_RESIZE1.load(Ordering::Acquire);
    let result = std::mem::transmute::<*mut c_void, ResizeBuffers1Fn>(original)(
        this, count, width, height, format, flags, node_masks, queues,
    );
    if result.is_ok() && !queues.is_null() {
        note_queues(this, queues);
    }
    after_call(result);
    result
}

unsafe fn note_queues(this: *mut c_void, queues: *const *mut c_void) {
    let Some(swapchain) = IDXGISwapChain::from_raw_borrowed(&this) else {
        return;
    };
    let (Some(made_with), Ok(description)) = (stored_queue(swapchain), swapchain.GetDesc()) else {
        return;
    };
    let named = std::slice::from_raw_parts(queues, description.BufferCount as usize);
    let same = named.iter().all(|queue| *queue as usize == made_with);
    if let Ok(mut other) = OTHER_QUEUES.lock() {
        *other = (!same).then_some((this as usize, made_with));
    }
}

fn seen(queue: usize) -> bool {
    SEEN.iter()
        .any(|entry| entry.load(Ordering::Acquire) == queue)
}

/// Address of the queue the swapchain was made with; `None`: its place is not known.
unsafe fn stored_queue(swapchain: &IDXGISwapChain) -> Option<usize> {
    let words = swapchain.as_raw().cast::<usize>();
    let place = QUEUE_PLACE.get()?;
    (words.read() == place.vtable).then(|| words.add(place.offset).read())
}

unsafe fn queue_at(address: usize) -> Option<ID3D12CommandQueue> {
    // A swapchain keeps the queue it was made with alive.
    seen(address)
        .then(|| ID3D12CommandQueue::from_raw_borrowed(&(address as *mut c_void)).cloned())
        .flatten()
}

/// The queue to draw on, or `None` if it is not certain: commands for the swapchain's buffers on
/// another one cost the game its device. Never waits.
pub(crate) unsafe fn draw_queue(
    swapchain: &IDXGISwapChain,
    device: &ID3D12Device,
) -> Option<ID3D12CommandQueue> {
    let Some(queue) = stored_queue(swapchain) else {
        let only = SEEN_COUNT.load(Ordering::Relaxed) == 1;
        return last_queue(device).filter(|_| only);
    };
    // Only `ResizeBuffers1` locks it otherwise.
    let other = OTHER_QUEUES.try_lock().ok()?;
    if *other == Some((swapchain.as_raw() as usize, queue)) {
        return None;
    }
    queue_at(queue)
}

/// The queue that last ran commands of this device. Never waits.
fn last_queue(device: &ID3D12Device) -> Option<ID3D12CommandQueue> {
    let last = LAST_QUEUE.try_lock().ok()?;
    let last = last
        .as_ref()
        .filter(|last| last.device.as_raw() == device.as_raw())?;
    Some(last.queue.clone())
}

/// After a call that tells of a lost device.
pub(crate) fn after_call(result: HRESULT) {
    if matches!(
        result,
        DXGI_ERROR_DEVICE_REMOVED
            | DXGI_ERROR_DEVICE_RESET
            | DXGI_ERROR_DEVICE_HUNG
            | DXGI_ERROR_DRIVER_INTERNAL_ERROR
    ) {
        device_lost();
    }
}

/// There is one D3D12 device for each adapter: while something refers to the lost one, the game
/// cannot create another. This may wait for the hook's thread, which calls it too, as soon as the
/// device is lost (`watch`): the game may create the new one without another present or resize.
/// A present that had begun before the loss ends first; later ones take no new references.
/// shortcut: that takes about 0.1 s, most of it the end of the device itself; a game that creates the
/// new one sooner and does not try again fails. Let go in a detour of `D3D12CreateDevice` if one does.
pub(crate) fn device_lost() {
    crate::monitor::device_lost();
    reset();
    if let Ok(mut last) = LAST_QUEUE.lock() {
        *last = None;
    }
}

fn before_resize(_this: *mut c_void) {
    crate::monitor::before_resize();
    // QI can give ResizeBuffers and Present different interface pointers. There is only one cached
    // generation, so dropping it for any resize is safe and guarantees its wrapped refs are gone.
    if let Ok(mut hook) = HOOK.lock() {
        clear_capture(&mut hook);
    }
}

/// Drops a D3D12 capture when the D3D11 producer takes over the shared control block.
pub(crate) fn reset() {
    if let Ok(mut hook) = HOOK.lock() {
        clear_capture(&mut hook);
    }
}

fn clear_capture(hook: &mut Hook) {
    if let Some(capture) = hook.capture.take() {
        unsafe {
            capture.context.ClearState();
            capture.context.Flush();
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) unsafe fn capture_frame(
    control: &mut SharedControl,
    event: HANDLE,
    this: *mut c_void,
    now: i64,
    stamp: i64,
    sample: &mut PerfSample,
    generation: &mut u64,
    sequence: &mut u64,
) -> Result<(), u32> {
    let Ok(mut hook) = HOOK.try_lock() else {
        sample.flags |= PERF_LOCK_BUSY;
        return Ok(());
    };
    let result = capture_locked(
        &mut hook, control, event, this, now, stamp, sample, generation, sequence,
    );
    if result.is_err() {
        clear_capture(&mut hook);
    }
    result
}

#[allow(clippy::too_many_arguments)]
unsafe fn capture_locked(
    hook: &mut Hook,
    control: &mut SharedControl,
    event: HANDLE,
    this: *mut c_void,
    now: i64,
    stamp: i64,
    sample: &mut PerfSample,
    generation: &mut u64,
    sequence: &mut u64,
) -> Result<(), u32> {
    let base = IDXGISwapChain::from_raw_borrowed(&this).ok_or(0xE000_0002u32)?;
    // This also preserves E_NOINTERFACE for Vulkan/other DXGI presenters.
    let device: ID3D12Device = base.GetDevice().map_err(|error| error.code().0 as u32)?;
    device
        .GetDeviceRemovedReason()
        .map_err(|error| error.code().0 as u32)?;
    let swapchain: IDXGISwapChain3 = base.cast().map_err(|error| error.code().0 as u32)?;
    let index = swapchain.GetCurrentBackBufferIndex();
    let backbuffer: ID3D12Resource = swapchain
        .GetBuffer(index)
        .map_err(|error| error.code().0 as u32)?;
    let description = backbuffer.GetDesc();
    debug_assert_eq!(description.SampleDesc.Count, 1);
    if description.SampleDesc.Count != 1 {
        return Err(E_NOINTERFACE.0 as u32);
    }
    let width = u32::try_from(description.Width).map_err(|_| E_NOINTERFACE.0 as u32)?;
    let swap_description = swapchain.GetDesc().map_err(|error| error.code().0 as u32)?;
    if index >= swap_description.BufferCount {
        return Err(0xE000_0005); // A concurrent resize will rebuild on the next Present.
    }
    let queue = match stored_queue(base) {
        Some(queue) => queue_at(queue),
        None => last_queue(&device),
    };
    let Some(queue) = queue else {
        return Ok(());
    };
    let current = hook.capture.as_ref().is_some_and(|capture| {
        capture.swapchain == this as usize
            && capture.width == width
            && capture.height == description.Height
            && capture.source_format == description.Format
            && capture.device12.as_raw() == device.as_raw()
            && capture.queue.as_raw() == queue.as_raw()
            && capture.wrapped.len() == swap_description.BufferCount as usize
    });
    if !current {
        if let Some(capture) = &hook.capture {
            // shortcut: follow one swapchain; switch only after it has been idle for one second.
            if capture.swapchain != this as usize && now - capture.last_capture < RETRY_100NS {
                return Ok(());
            }
        }
        clear_capture(hook);
        *generation += 1;
        hook.capture = Some(build(
            *generation,
            control,
            this,
            device,
            queue,
            &description,
            swap_description.BufferCount,
        )?);
    }
    let capture = hook.capture.as_mut().expect("D3D12 capture was built");
    capture.last_capture = now;
    let wrapped = &mut capture.wrapped[index as usize];
    if wrapped
        .as_ref()
        .is_none_or(|wrapped| wrapped.source.as_raw() != backbuffer.as_raw())
    {
        *wrapped = None;
        let flags = D3D11_RESOURCE_FLAGS::default();
        let mut resource = None;
        capture
            .on12
            .CreateWrappedResource(
                &backbuffer,
                &flags,
                D3D12_RESOURCE_STATE_PRESENT,
                D3D12_RESOURCE_STATE_PRESENT,
                &mut resource,
            )
            .map_err(|error| error.code().0 as u32)?;
        *wrapped = Some(Wrapped {
            source: backbuffer.clone(),
            resource: resource.ok_or(E_FAIL.0 as u32)?,
        });
    }

    let Some(slot_index) = crate::claim_slot(control)? else {
        sample.flags |= PERF_NO_SLOT;
        return Ok(());
    };
    let perf = control.perf_enabled_flag().load(Ordering::Relaxed) != 0;
    if perf {
        sample.slot = slot_index as u32;
        let last = capture.last_use[slot_index];
        sample.idle = if last > 0 {
            (now - last).clamp(0, u32::MAX as i64) as u32
        } else {
            0
        };
        capture.last_use[slot_index] = now;
    }
    let slot = &capture.slots[slot_index];
    let mark = qpc_100ns();
    let acquired = acquire(&slot.mutex, FREE, 0);
    if perf {
        sample.acquire_code = acquired;
    }
    sample.acquire = (qpc_100ns() - mark) as u32;
    match acquired {
        0 => capture.timeouts[slot_index] = 0,
        WAIT_TIMEOUT_CODE => {
            control.slots[slot_index].set_state(SlotState::Free);
            control.dropped_counter().fetch_add(1, Ordering::Relaxed);
            capture.timeouts[slot_index] += 1;
            return if capture.timeouts[slot_index] >= MAX_SLOT_TIMEOUTS {
                Err(WAIT_TIMEOUT_CODE)
            } else {
                Ok(())
            };
        }
        code => return Err(code),
    }

    let mark = qpc_100ns();
    let wrapped = capture.wrapped[index as usize]
        .as_ref()
        .expect("current back buffer was wrapped")
        .resource
        .clone();
    let resources = [Some(wrapped)];
    capture.on12.AcquireWrappedResources(&resources);
    let source = resources[0].as_ref().expect("wrapped resource exists");
    capture.context.CopyResource(&slot.texture, source);
    capture.on12.ReleaseWrappedResources(&resources);
    sample.copy = (qpc_100ns() - mark) as u32;

    let mark = qpc_100ns();
    let released = release(&slot.mutex, READY);
    sample.release = (qpc_100ns() - mark) as u32;
    if released != 0 {
        return Err(released);
    }
    let mark = qpc_100ns();
    capture.context.Flush();
    sample.flush = (qpc_100ns() - mark) as u32;
    sample.flags |= PERF_CAPTURED;
    crate::publish_slot(control, event, slot_index, sequence, stamp);
    Ok(())
}

unsafe fn build(
    generation: u64,
    control: &mut SharedControl,
    this: *mut c_void,
    device12: ID3D12Device,
    queue: ID3D12CommandQueue,
    description: &windows::Win32::Graphics::Direct3D12::D3D12_RESOURCE_DESC,
    buffer_count: u32,
) -> Result<Capture, u32> {
    let width = u32::try_from(description.Width).map_err(|_| E_NOINTERFACE.0 as u32)?;
    control.last_width = width;
    control.last_height = description.Height;
    control.last_format = description.Format.0 as u32;
    control.last_step = 0;
    let shared_format = shareable_format(description.Format).ok_or(E_NOINTERFACE.0 as u32)?;
    let queue = queue;
    let queue_unknown: IUnknown = queue.cast().map_err(|error| error.code().0 as u32)?;
    let queues = [Some(queue_unknown)];
    let mut device11 = None;
    let mut context = None;
    control.last_step = 50;
    let d3d11 = LoadLibraryW(w!("d3d11.dll")).map_err(|_| E_FAIL.0 as u32)?;
    let create = GetProcAddress(d3d11, s!("D3D11On12CreateDevice")).ok_or(E_FAIL.0 as u32)?;
    let create = std::mem::transmute::<_, CreateDevice11On12Fn>(create);
    create(
        device12.as_raw(),
        0,
        [D3D_FEATURE_LEVEL_11_0].as_ptr(),
        1,
        queues.as_ptr() as *mut Option<IUnknown>,
        1,
        0,
        &mut device11,
        &mut context,
        std::ptr::null_mut(),
    )
    .ok()
    .map_err(|error| error.code().0 as u32)?;
    control.last_step = 51;
    let device11: ID3D11Device = device11.ok_or(E_FAIL.0 as u32)?;
    let context: ID3D11DeviceContext = context.ok_or(E_FAIL.0 as u32)?;
    let on12: ID3D11On12Device = device11.cast().map_err(|error| error.code().0 as u32)?;
    control.last_step = 52;
    control.feature_level = device11.GetFeatureLevel().0 as u32;
    let slots = crate::create_slots(
        generation,
        control,
        &device11,
        width,
        description.Height,
        shared_format,
    )?;
    Ok(Capture {
        swapchain: this as usize,
        device12,
        device11,
        on12,
        context,
        queue,
        slots,
        wrapped: (0..buffer_count).map(|_| None).collect(),
        width,
        height: description.Height,
        source_format: description.Format,
        last_capture: 0,
        timeouts: [0; 2],
        last_use: [0; 2],
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::Graphics::Direct3D12::{D3D12CreateDevice, ID3D12Device5};
    use windows::Win32::Graphics::Dxgi::Common::{
        DXGI_FORMAT_B8G8R8A8_UNORM_SRGB, DXGI_FORMAT_R16G16B16A16_FLOAT,
        DXGI_FORMAT_R32G32B32A32_FLOAT,
    };

    /// Tests share the one device of the adapter, and one of them loses it.
    static DEVICE: Mutex<()> = Mutex::new(());

    #[test]
    fn d3d12_uses_the_d3d11_format_mapping() {
        assert_eq!(
            shareable_format(DXGI_FORMAT_B8G8R8A8_UNORM_SRGB),
            Some(DXGI_FORMAT_B8G8R8A8_UNORM)
        );
        assert_eq!(
            shareable_format(DXGI_FORMAT_R16G16B16A16_FLOAT),
            Some(DXGI_FORMAT_R16G16B16A16_FLOAT)
        );
        assert_eq!(shareable_format(DXGI_FORMAT_R32G32B32A32_FLOAT), None);
    }

    /// As a game that notices the loss itself: no present and no resize in between.
    #[test]
    #[ignore = "needs a Direct3D 12 GPU"]
    fn a_lost_device_is_let_go_at_once() {
        unsafe fn create() -> windows::core::Result<ID3D12Device> {
            let mut device = None;
            D3D12CreateDevice(None::<&IUnknown>, D3D_FEATURE_LEVEL_11_0, &mut device)?;
            device.ok_or_else(|| E_FAIL.into())
        }
        unsafe fn wait_for(what: &str, done: impl Fn() -> bool) {
            let start = std::time::Instant::now();
            while !done() {
                assert!(start.elapsed().as_secs() < 5, "{what}");
                std::thread::yield_now();
            }
            println!("{what}: {:?}", start.elapsed());
        }
        let _one = DEVICE.lock();
        unsafe {
            start_watch();
            for _ in 0..3 {
                let device = create().unwrap();
                let queue = D3D12_COMMAND_QUEUE_DESC::default();
                let queues: [ID3D12CommandQueue; 2] =
                    [(); 2].map(|()| device.CreateCommandQueue(&queue).unwrap());
                let fence = || {
                    let last = LAST_QUEUE.lock().unwrap();
                    last.as_ref()?.watched.as_ref().map(|fence| fence.as_raw())
                };
                remember(&queues[0]);
                wait_for("watched", || fence().is_some());
                // Another queue of the same device keeps it.
                let before = fence();
                remember(&queues[1]);
                assert_eq!(fence(), before);
                device.cast::<ID3D12Device5>().unwrap().RemoveDevice();
                drop((queues, device));
                let gone = || LAST_QUEUE.lock().unwrap().is_none();
                wait_for("let go", gone);
                create().unwrap();
            }
        }
    }

    #[test]
    #[ignore = "needs a Direct3D 12 GPU"]
    fn the_place_of_the_queue_is_found() {
        let _one = DEVICE.lock();
        unsafe { d3d12_entry_points().unwrap() };
        let place = QUEUE_PLACE.get().expect("both swapchains agree");
        println!("byte {}", place.offset * size_of::<usize>());
        assert!(place.offset * size_of::<usize>() < SWAPCHAIN_BYTES / 2);
    }
}
