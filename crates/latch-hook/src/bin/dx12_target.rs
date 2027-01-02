//! Standalone Direct3D 12 app: a test target for the DXGI hook (tools\policy-check.ps1).
//! It never links the hook. Usage: dx12_target [seconds] [--load-d3d11] [--resize]
//! [--hdr | --pq | --sdr10] [--still] [--borderless] [--retry] [--fps N] [--fullscreen] [--recreate | --software] [--two-queues] [--busy-queues] [--remove | --remove-quietly] [--debug] [--loading N]
//! `--resize` recreates the buffers after 3 s. `--recreate` goes on with a new device and swapchain at half
//! time, `--software` with one of Windows' software adapter. `--fullscreen` is in exclusive fullscreen in the
//! second and the last quarter of the time. `--still` shows one colour. `--borderless` covers the primary monitor. `--fps` presents without vsync,
//! `--retry` presents a frame until the queue of frames has room (`DXGI_PRESENT_DO_NOT_WAIT`).
//! `--two-queues` also uses a second direct queue after each frame, `--busy-queues` two more from three threads
//! all the time. `--remove` loses the device at half time, presents and goes on with a new one;
//! `--remove-quietly` does not present in between, and tries for 2 s to get the new one. `--debug` prints what the debug layer says.
//! `--loading` shows its window but presents nothing for N seconds.
//! `--hdr` presents FP16 (scRGB), `--pq` 10-bit HDR10
//! (PQ, BT.2020). Both draw static neutral thirds, left to right: 100, 203 and 1000 nits.
//! `--sdr10` presents the picture of `--pq` as plain 10-bit SDR.

use std::time::{Duration, Instant};

use windows::Win32::Foundation::{HANDLE, HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::Graphics::Direct3D::D3D_FEATURE_LEVEL_11_0;
use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020, DXGI_FORMAT_B8G8R8A8_UNORM,
    DXGI_FORMAT_R10G10B10A2_UNORM, DXGI_FORMAT_R16G16B16A16_FLOAT, DXGI_FORMAT_UNKNOWN,
    DXGI_SAMPLE_DESC,
};
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory2, DXGI_CREATE_FACTORY_FLAGS, DXGI_ERROR_WAS_STILL_DRAWING, DXGI_PRESENT,
    DXGI_PRESENT_DO_NOT_WAIT, DXGI_SWAP_CHAIN_DESC1, DXGI_SWAP_CHAIN_FLAG,
    DXGI_SWAP_EFFECT_FLIP_DISCARD, DXGI_USAGE_RENDER_TARGET_OUTPUT, IDXGIFactory4, IDXGISwapChain3,
};
use windows::Win32::System::LibraryLoader::{GetModuleHandleW, LoadLibraryW};
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{IUnknown, Interface, w};

/// With two the game waits for a buffer before its queue of frames is full, and nothing is refused.
fn buffer_count() -> u32 {
    if flag("--retry") { 6 } else { 2 }
}

/// 100, 203 and 1000 nits in scRGB (nits / 80) and as PQ code values.
const SCRGB_LEVELS: [f32; 3] = [1.25, 2.5375, 12.5];
const PQ_LEVELS: [f32; 3] = [0.5081, 0.5806, 0.7518];

fn main() {
    if let Err(error) = run() {
        eprintln!("dx12 target failed: {error}");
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

fn transition(
    resource: &ID3D12Resource,
    before: D3D12_RESOURCE_STATES,
    after: D3D12_RESOURCE_STATES,
) -> D3D12_RESOURCE_BARRIER {
    D3D12_RESOURCE_BARRIER {
        Type: D3D12_RESOURCE_BARRIER_TYPE_TRANSITION,
        Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
        Anonymous: D3D12_RESOURCE_BARRIER_0 {
            Transition: std::mem::ManuallyDrop::new(D3D12_RESOURCE_TRANSITION_BARRIER {
                // Borrowed for the barrier only: no AddRef, never dropped (windows-rs sample pattern).
                pResource: unsafe { std::mem::transmute_copy(resource) },
                Subresource: D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES,
                StateBefore: before,
                StateAfter: after,
            }),
        },
    }
}

fn flag(name: &str) -> bool {
    std::env::args().any(|arg| arg == name)
}

struct Game {
    device: ID3D12Device,
    queue: ID3D12CommandQueue,
    other_queue: Option<ID3D12CommandQueue>,
    swapchain: IDXGISwapChain3,
    heap: ID3D12DescriptorHeap,
    buffers: Vec<(ID3D12Resource, D3D12_CPU_DESCRIPTOR_HANDLE)>,
    allocator: ID3D12CommandAllocator,
    list: ID3D12GraphicsCommandList,
    fence: ID3D12Fence,
    frame: u64,
}

impl Game {
    unsafe fn new(window: HWND, software: bool) -> windows::core::Result<Self> {
        unsafe {
            let factory: IDXGIFactory4 = CreateDXGIFactory2(DXGI_CREATE_FACTORY_FLAGS(0))?;
            let adapter = software
                .then(|| factory.EnumWarpAdapter::<IUnknown>())
                .transpose()?;
            let mut device: Option<ID3D12Device> = None;
            D3D12CreateDevice(adapter.as_ref(), D3D_FEATURE_LEVEL_11_0, &mut device)?;
            let device = device.expect("D3D12CreateDevice returned a device");
            let direct = D3D12_COMMAND_QUEUE_DESC {
                Type: D3D12_COMMAND_LIST_TYPE_DIRECT,
                ..Default::default()
            };
            let queue: ID3D12CommandQueue = device.CreateCommandQueue(&direct)?;
            let format = if flag("--pq") || flag("--sdr10") {
                DXGI_FORMAT_R10G10B10A2_UNORM
            } else if flag("--hdr") {
                DXGI_FORMAT_R16G16B16A16_FLOAT
            } else {
                DXGI_FORMAT_B8G8R8A8_UNORM
            };
            let description = DXGI_SWAP_CHAIN_DESC1 {
                Format: format,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
                BufferCount: buffer_count(),
                SwapEffect: DXGI_SWAP_EFFECT_FLIP_DISCARD,
                ..Default::default()
            };
            let swapchain: IDXGISwapChain3 = factory
                .CreateSwapChainForHwnd(&queue, window, &description, None, None)?
                .cast()?;
            if flag("--pq")
                && let Err(error) =
                    swapchain.SetColorSpace1(DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020)
            {
                eprintln!("dx12 target: HDR10 colour space not set: {error}");
            }
            let allocator: ID3D12CommandAllocator =
                device.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT)?;
            let list: ID3D12GraphicsCommandList =
                device.CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &allocator, None)?;
            list.Close()?;
            let mut game = Self {
                other_queue: flag("--two-queues")
                    .then(|| device.CreateCommandQueue(&direct))
                    .transpose()?,
                heap: device.CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                    Type: D3D12_DESCRIPTOR_HEAP_TYPE_RTV,
                    NumDescriptors: buffer_count(),
                    ..Default::default()
                })?,
                fence: device.CreateFence(0, D3D12_FENCE_FLAG_NONE)?,
                buffers: Vec::new(),
                frame: 0,
                device,
                queue,
                swapchain,
                allocator,
                list,
            };
            game.get_buffers()?;
            if flag("--busy-queues") {
                let queues: [ID3D12CommandQueue; 2] = [
                    game.device.CreateCommandQueue(&direct)?,
                    game.device.CreateCommandQueue(&direct)?,
                ];
                for thread in 0..3 {
                    let queues = queues.clone();
                    std::thread::spawn(move || {
                        for turn in thread.. {
                            queues[turn % 2].ExecuteCommandLists(&[]);
                            std::hint::spin_loop();
                        }
                    });
                }
            }
            Ok(game)
        }
    }

    unsafe fn get_buffers(&mut self) -> windows::core::Result<()> {
        unsafe {
            let kind = D3D12_DESCRIPTOR_HEAP_TYPE_RTV;
            let step = self.device.GetDescriptorHandleIncrementSize(kind) as usize;
            let base = self.heap.GetCPUDescriptorHandleForHeapStart();
            for index in 0..buffer_count() {
                let buffer: ID3D12Resource = self.swapchain.GetBuffer(index)?;
                let handle = D3D12_CPU_DESCRIPTOR_HANDLE {
                    ptr: base.ptr + index as usize * step,
                };
                self.device.CreateRenderTargetView(&buffer, None, handle);
                self.buffers.push((buffer, handle));
            }
            Ok(())
        }
    }

    unsafe fn resize(&mut self, width: u32, height: u32) -> windows::core::Result<()> {
        unsafe {
            // ResizeBuffers requires every game-held backbuffer reference released.
            self.buffers.clear();
            let (format, flags) = (DXGI_FORMAT_UNKNOWN, DXGI_SWAP_CHAIN_FLAG(0));
            self.swapchain
                .ResizeBuffers(0, width, height, format, flags)?;
            self.get_buffers()
        }
    }

    unsafe fn draw(&mut self, shade: f32) -> windows::core::Result<()> {
        unsafe {
            let index = self.swapchain.GetCurrentBackBufferIndex();
            let (buffer, handle) = &self.buffers[index as usize];
            let list = &self.list;
            self.allocator.Reset()?;
            list.Reset(&self.allocator, None)?;
            list.ResourceBarrier(&[transition(
                buffer,
                D3D12_RESOURCE_STATE_PRESENT,
                D3D12_RESOURCE_STATE_RENDER_TARGET,
            )]);
            let levels = if flag("--pq") || flag("--sdr10") {
                Some(PQ_LEVELS)
            } else {
                flag("--hdr").then_some(SCRGB_LEVELS)
            };
            if let Some(levels) = levels {
                let size = buffer.GetDesc();
                let width = size.Width as i32;
                for (third, level) in (0..).zip(levels) {
                    let rect = RECT {
                        left: width * third / 3,
                        top: 0,
                        right: width * (third + 1) / 3,
                        bottom: size.Height as i32,
                    };
                    let colour = [level, level, level, 1.0];
                    list.ClearRenderTargetView(*handle, &colour, Some(&[rect]));
                }
            } else {
                list.ClearRenderTargetView(*handle, &[0.35, shade, 0.15, 1.0], None);
            }
            list.ResourceBarrier(&[transition(
                buffer,
                D3D12_RESOURCE_STATE_RENDER_TARGET,
                D3D12_RESOURCE_STATE_PRESENT,
            )]);
            list.Close()?;
            self.queue.ExecuteCommandLists(&[Some(list.cast()?)]);
            if let Some(other) = &self.other_queue {
                other.ExecuteCommandLists(&[]);
            }
            self.frame += 1;
            Ok(())
        }
    }

    /// One frame in flight keeps the single allocator safe to reset.
    unsafe fn finish(&self) -> windows::core::Result<()> {
        unsafe {
            self.queue.Signal(&self.fence, self.frame)?;
            if self.fence.GetCompletedValue() < self.frame {
                // Without an event it returns when the frame is done.
                self.fence
                    .SetEventOnCompletion(self.frame, HANDLE(std::ptr::null_mut()))?;
            }
            Ok(())
        }
    }

    unsafe fn print_messages(&self) {
        unsafe {
            let Ok(messages) = self.device.cast::<ID3D12InfoQueue>() else {
                return;
            };
            for index in 0..messages.GetNumStoredMessages() {
                let mut bytes = 0;
                let _ = messages.GetMessage(index, None, &mut bytes);
                let mut data = vec![0u64; bytes.div_ceil(8)];
                let message = data.as_mut_ptr().cast::<D3D12_MESSAGE>();
                if messages
                    .GetMessage(index, Some(message), &mut bytes)
                    .is_ok()
                {
                    let text = std::ffi::CStr::from_ptr((*message).pDescription.cast());
                    eprintln!("debug layer: {}", text.to_string_lossy());
                }
            }
            messages.ClearStoredMessages();
        }
    }
}

fn run() -> windows::core::Result<()> {
    let seconds: u64 = std::env::args()
        .nth(1)
        .and_then(|value| value.parse().ok())
        .unwrap_or(5);
    let fps: Option<f64> = std::env::args()
        .skip_while(|arg| arg != "--fps")
        .nth(1)
        .and_then(|value| value.parse().ok());
    let loading: u64 = std::env::args()
        .skip_while(|arg| arg != "--loading")
        .nth(1)
        .and_then(|value| value.parse().ok())
        .unwrap_or(0);
    let (fullscreen, software) = (flag("--fullscreen"), flag("--software"));
    unsafe {
        if fullscreen {
            // Otherwise a scaled desktop reports a smaller size than it has.
            let _ = SetProcessDPIAware();
        }
        if flag("--load-d3d11") {
            LoadLibraryW(w!("d3d11.dll"))?;
        }
        if flag("--debug") {
            let mut debug: Option<ID3D12Debug1> = None;
            D3D12GetDebugInterface(&mut debug)?;
            let debug = debug.expect("the debug layer is there");
            debug.EnableDebugLayer();
            debug.SetEnableGPUBasedValidation(true);
        }
        let instance = GetModuleHandleW(None)?;
        let class = WNDCLASSW {
            lpfnWndProc: Some(window_proc),
            hInstance: instance.into(),
            lpszClassName: w!("LatchDx12Target"),
            ..Default::default()
        };
        RegisterClassW(&class);
        let (style, x, y, width, height) = if flag("--borderless") {
            let size = (GetSystemMetrics(SM_CXSCREEN), GetSystemMetrics(SM_CYSCREEN));
            (WS_POPUP, 0, 0, size.0, size.1)
        } else {
            (WS_OVERLAPPEDWINDOW, CW_USEDEFAULT, CW_USEDEFAULT, 640, 360)
        };
        let window = CreateWindowExW(
            WINDOW_EX_STYLE::default(),
            w!("LatchDx12Target"),
            w!("Latch D3D12 target"),
            style | WS_VISIBLE,
            x,
            y,
            width,
            height,
            None,
            None,
            Some(instance.into()),
            None,
        )?;
        let mut game = Game::new(window, false)?;
        let duration = Duration::from_secs(seconds);
        let started = Instant::now();
        let (mut resized, mut recreated, mut exclusive) = (false, false, false);
        let (mut frame, mut refused) = (0u32, 0u32);
        while started.elapsed() < duration {
            let mut message = MSG::default();
            while PeekMessageW(&mut message, None, 0, 0, PM_REMOVE).as_bool() {
                let _ = TranslateMessage(&message);
                DispatchMessageW(&message);
            }
            if started.elapsed() < Duration::from_secs(loading) {
                std::thread::sleep(Duration::from_millis(10));
                continue;
            }
            if flag("--resize") && !resized && started.elapsed() >= Duration::from_secs(3) {
                game.resize(960, 540)?;
                resized = true;
            }
            if (flag("--remove") || flag("--remove-quietly"))
                && !recreated
                && started.elapsed() >= duration / 2
            {
                game.device.cast::<ID3D12Device5>()?.RemoveDevice();
                if flag("--remove") {
                    let _ = game.draw(0.0);
                    let result = game.swapchain.Present(1, DXGI_PRESENT(0));
                    eprintln!("dx12 target device removed: {result:?}");
                }
                drop(game);
                let lost = Instant::now();
                game = loop {
                    match Game::new(window, false) {
                        Ok(game) => break game,
                        Err(error) if lost.elapsed() > Duration::from_secs(2) => return Err(error),
                        Err(_) => std::thread::sleep(Duration::from_millis(1)),
                    }
                };
                eprintln!("dx12 target new device after {:?}", lost.elapsed());
                recreated = true;
            }
            if (flag("--recreate") || software) && !recreated && started.elapsed() >= duration / 2 {
                game.print_messages();
                drop(game);
                game = Game::new(window, software)?;
                recreated = true;
            }
            let quarter = started.elapsed().as_millis() * 4 / duration.as_millis().max(1);
            if fullscreen && exclusive != (quarter % 2 == 1) {
                exclusive = !exclusive;
                game.buffers.clear();
                let state = game.swapchain.SetFullscreenState(exclusive, None);
                game.resize(0, 0)?;
                let mut now = Default::default();
                let _ = game.swapchain.GetFullscreenState(Some(&mut now), None);
                let size = game.swapchain.GetDesc1()?;
                eprintln!(
                    "dx12 target fullscreen wanted={exclusive} is={} {}x{} {state:?}",
                    now.as_bool(),
                    size.Width,
                    size.Height,
                );
            }
            if let Some(fps) = fps {
                let due = Duration::from_secs_f64(f64::from(frame) / fps);
                while started.elapsed() < due {
                    std::hint::spin_loop();
                }
            }
            let shade = if flag("--still") { 60 } else { frame % 120 };
            game.draw(shade as f32 / 120.0)?;
            let flags = if flag("--retry") {
                DXGI_PRESENT_DO_NOT_WAIT
            } else {
                DXGI_PRESENT(0)
            };
            loop {
                let result = game.swapchain.Present(fps.is_none().into(), flags);
                if result != DXGI_ERROR_WAS_STILL_DRAWING {
                    result.ok()?;
                    break;
                }
                refused += 1;
                std::thread::sleep(Duration::from_millis(1));
            }
            frame += 1;
            game.finish()?;
        }
        if exclusive {
            let _ = game.swapchain.SetFullscreenState(false, None);
        }
        game.print_messages();
        eprintln!(
            "dx12 target presents={frame} resized={resized} recreated={recreated} refused={refused}"
        );
    }
    Ok(())
}
