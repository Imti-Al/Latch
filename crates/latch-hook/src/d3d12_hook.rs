//! Native Direct3D 12 capture through D3D11On12.
//!
//! A DIRECT-queue `ExecuteCommandLists` detour remembers the last submitting queue. The DXGI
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
use std::sync::Mutex;
use std::sync::atomic::{AtomicPtr, Ordering};

use minhook::MinHook;
use windows::Win32::Foundation::{E_FAIL, E_NOINTERFACE, HANDLE, HINSTANCE, HWND};
use windows::Win32::Graphics::Direct3D::{D3D_FEATURE_LEVEL, D3D_FEATURE_LEVEL_11_0};
use windows::Win32::Graphics::Direct3D11::{ID3D11Device, ID3D11DeviceContext, ID3D11Resource};
use windows::Win32::Graphics::Direct3D11on12::{D3D11_RESOURCE_FLAGS, ID3D11On12Device};
use windows::Win32::Graphics::Direct3D12::{
    D3D12_COMMAND_LIST_TYPE_DIRECT, D3D12_COMMAND_QUEUE_DESC, D3D12_COMMAND_QUEUE_FLAG_NONE,
    D3D12_RESOURCE_STATE_PRESENT, ID3D12CommandQueue, ID3D12Device, ID3D12Resource,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC,
};
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory2, DXGI_CREATE_FACTORY_FLAGS, DXGI_SWAP_CHAIN_DESC1,
    DXGI_SWAP_EFFECT_FLIP_DISCARD, DXGI_USAGE_RENDER_TARGET_OUTPUT, IDXGIFactory4, IDXGISwapChain,
    IDXGISwapChain3,
};
use windows::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress, LoadLibraryW};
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
}

// shortcut: one last DIRECT queue, matched by device; add per-device history if multi-queue games need it.
static LAST_QUEUE: Mutex<Option<LastQueue>> = Mutex::new(None);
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
    Ok(())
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
        Ok((
            Interface::vtable(&queue).ExecuteCommandLists as *mut c_void,
            Interface::vtable(&base).ResizeBuffers as *mut c_void,
            Interface::vtable(&swapchain).ResizeBuffers1 as *mut c_void,
        ))
    })();
    let _ = DestroyWindow(window);
    result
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
        && let Ok(mut last) = LAST_QUEUE.try_lock()
        && !last
            .as_ref()
            .is_some_and(|last| last.queue.as_raw() == this)
    {
        let mut device = None;
        if queue.GetDevice(&mut device).is_ok()
            && let Some(device) = device
        {
            *last = Some(LastQueue {
                device,
                queue: queue.clone(),
            });
        }
    }
    let original = ORIGINAL_EXECUTE.load(Ordering::Acquire);
    std::mem::transmute::<*mut c_void, ExecuteCommandListsFn>(original)(this, count, lists);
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
    std::mem::transmute::<*mut c_void, ResizeBuffersFn>(original)(
        this, count, width, height, format, flags,
    )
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
    std::mem::transmute::<*mut c_void, ResizeBuffers1Fn>(original)(
        this, count, width, height, format, flags, node_masks, queues,
    )
}

fn before_resize(_this: *mut c_void) {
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
    let queue = {
        let Ok(last) = LAST_QUEUE.try_lock() else {
            return Ok(());
        };
        let Some(last) = last.as_ref() else {
            return Ok(());
        };
        if last.device.as_raw() != device.as_raw() {
            return Ok(());
        }
        last.queue.clone()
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
    use windows::Win32::Graphics::Dxgi::Common::{
        DXGI_FORMAT_B8G8R8A8_UNORM_SRGB, DXGI_FORMAT_R16G16B16A16_FLOAT,
        DXGI_FORMAT_R32G32B32A32_FLOAT,
    };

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
}
