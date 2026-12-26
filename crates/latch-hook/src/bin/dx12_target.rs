//! Standalone Direct3D 12 app: a test target for the DXGI hook (tools\policy-check.ps1).
//! It never links the hook. Usage: dx12_target [seconds] [--load-d3d11] [--resize]
//! [--hdr | --pq | --sdr10]
//! `--resize` recreates the buffers after 3 s. `--hdr` presents FP16 (scRGB), `--pq` 10-bit HDR10
//! (PQ, BT.2020). Both draw static neutral thirds, left to right: 100, 203 and 1000 nits.
//! `--sdr10` presents the picture of `--pq` as plain 10-bit SDR.

use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::Graphics::Direct3D::D3D_FEATURE_LEVEL_11_0;
use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020, DXGI_FORMAT_B8G8R8A8_UNORM,
    DXGI_FORMAT_R10G10B10A2_UNORM, DXGI_FORMAT_R16G16B16A16_FLOAT, DXGI_FORMAT_UNKNOWN,
    DXGI_SAMPLE_DESC,
};
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory2, DXGI_CREATE_FACTORY_FLAGS, DXGI_PRESENT, DXGI_SWAP_CHAIN_DESC1,
    DXGI_SWAP_CHAIN_FLAG, DXGI_SWAP_EFFECT_FLIP_DISCARD, DXGI_USAGE_RENDER_TARGET_OUTPUT,
    IDXGIFactory4, IDXGISwapChain3,
};
use windows::Win32::System::LibraryLoader::{GetModuleHandleW, LoadLibraryW};
use windows::Win32::System::Threading::{CreateEventW, INFINITE, WaitForSingleObject};
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{Interface, w};

const BUFFERS: u32 = 2;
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

fn run() -> windows::core::Result<()> {
    let seconds: u64 = std::env::args()
        .nth(1)
        .and_then(|value| value.parse().ok())
        .unwrap_or(5);
    unsafe {
        if std::env::args().any(|arg| arg == "--load-d3d11") {
            LoadLibraryW(w!("d3d11.dll"))?;
        }
        let instance = GetModuleHandleW(None)?;
        let class = WNDCLASSW {
            lpfnWndProc: Some(window_proc),
            hInstance: instance.into(),
            lpszClassName: w!("LatchDx12Target"),
            ..Default::default()
        };
        RegisterClassW(&class);
        let window = CreateWindowExW(
            WINDOW_EX_STYLE::default(),
            w!("LatchDx12Target"),
            w!("Latch D3D12 target"),
            WS_OVERLAPPEDWINDOW | WS_VISIBLE,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            640,
            360,
            None,
            None,
            Some(instance.into()),
            None,
        )?;
        let mut device: Option<ID3D12Device> = None;
        D3D12CreateDevice(None, D3D_FEATURE_LEVEL_11_0, &mut device)?;
        let device = device.expect("D3D12CreateDevice returned a device");
        let queue: ID3D12CommandQueue = device.CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC {
            Type: D3D12_COMMAND_LIST_TYPE_DIRECT,
            ..Default::default()
        })?;
        let factory: IDXGIFactory4 = CreateDXGIFactory2(DXGI_CREATE_FACTORY_FLAGS(0))?;
        let pq = std::env::args().any(|arg| arg == "--pq");
        let sdr10 = std::env::args().any(|arg| arg == "--sdr10");
        let (format, levels) = if pq || sdr10 {
            (DXGI_FORMAT_R10G10B10A2_UNORM, Some(PQ_LEVELS))
        } else if std::env::args().any(|arg| arg == "--hdr") {
            (DXGI_FORMAT_R16G16B16A16_FLOAT, Some(SCRGB_LEVELS))
        } else {
            (DXGI_FORMAT_B8G8R8A8_UNORM, None)
        };
        let description = DXGI_SWAP_CHAIN_DESC1 {
            Format: format,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
            BufferCount: BUFFERS,
            SwapEffect: DXGI_SWAP_EFFECT_FLIP_DISCARD,
            ..Default::default()
        };
        let swapchain: IDXGISwapChain3 = factory
            .CreateSwapChainForHwnd(&queue, window, &description, None, None)?
            .cast()?;
        if pq {
            if let Err(error) = swapchain.SetColorSpace1(DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020)
            {
                eprintln!("dx12 target: HDR10 colour space not set: {error}");
            }
        }
        let heap: ID3D12DescriptorHeap =
            device.CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                Type: D3D12_DESCRIPTOR_HEAP_TYPE_RTV,
                NumDescriptors: BUFFERS,
                ..Default::default()
            })?;
        let step = device.GetDescriptorHandleIncrementSize(D3D12_DESCRIPTOR_HEAP_TYPE_RTV) as usize;
        let base = heap.GetCPUDescriptorHandleForHeapStart();
        let mut buffers = Vec::new();
        for index in 0..BUFFERS {
            let buffer: ID3D12Resource = swapchain.GetBuffer(index)?;
            let handle = D3D12_CPU_DESCRIPTOR_HANDLE {
                ptr: base.ptr + index as usize * step,
            };
            device.CreateRenderTargetView(&buffer, None, handle);
            buffers.push((buffer, handle));
        }
        let allocator: ID3D12CommandAllocator =
            device.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT)?;
        let list: ID3D12GraphicsCommandList =
            device.CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &allocator, None)?;
        list.Close()?;
        let fence: ID3D12Fence = device.CreateFence(0, D3D12_FENCE_FLAG_NONE)?;
        let event = CreateEventW(None, false, false, None)?;
        let started = std::time::Instant::now();
        let resize = std::env::args().any(|arg| arg == "--resize");
        let mut resized = false;
        let mut frame = 0u64;
        while started.elapsed().as_secs() < seconds {
            let mut message = MSG::default();
            while PeekMessageW(&mut message, None, 0, 0, PM_REMOVE).as_bool() {
                let _ = TranslateMessage(&message);
                DispatchMessageW(&message);
            }
            if resize && !resized && started.elapsed() >= std::time::Duration::from_secs(3) {
                buffers.clear(); // ResizeBuffers requires every game-held backbuffer reference released.
                swapchain.ResizeBuffers(
                    0,
                    960,
                    540,
                    DXGI_FORMAT_UNKNOWN,
                    DXGI_SWAP_CHAIN_FLAG(0),
                )?;
                for index in 0..BUFFERS {
                    let buffer: ID3D12Resource = swapchain.GetBuffer(index)?;
                    let handle = D3D12_CPU_DESCRIPTOR_HANDLE {
                        ptr: base.ptr + index as usize * step,
                    };
                    device.CreateRenderTargetView(&buffer, None, handle);
                    buffers.push((buffer, handle));
                }
                resized = true;
            }
            let (buffer, handle) = &buffers[swapchain.GetCurrentBackBufferIndex() as usize];
            allocator.Reset()?;
            list.Reset(&allocator, None)?;
            list.ResourceBarrier(&[transition(
                buffer,
                D3D12_RESOURCE_STATE_PRESENT,
                D3D12_RESOURCE_STATE_RENDER_TARGET,
            )]);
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
                let shade = (frame % 120) as f32 / 120.0;
                list.ClearRenderTargetView(*handle, &[0.35, shade, 0.15, 1.0], None);
            }
            list.ResourceBarrier(&[transition(
                buffer,
                D3D12_RESOURCE_STATE_RENDER_TARGET,
                D3D12_RESOURCE_STATE_PRESENT,
            )]);
            list.Close()?;
            queue.ExecuteCommandLists(&[Some(list.cast()?)]);
            swapchain.Present(1, DXGI_PRESENT(0)).ok()?;
            frame += 1;
            // One frame in flight keeps the single allocator safe to reset.
            queue.Signal(&fence, frame)?;
            if fence.GetCompletedValue() < frame {
                fence.SetEventOnCompletion(frame, event)?;
                WaitForSingleObject(event, INFINITE);
            }
        }
        eprintln!("dx12 target presents={frame} resized={resized}");
    }
    Ok(())
}
