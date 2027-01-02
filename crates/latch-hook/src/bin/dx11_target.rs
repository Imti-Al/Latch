use std::time::Duration;

use windows::Win32::Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::Graphics::Direct3D::{
    D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_WARP, D3D_FEATURE_LEVEL_11_0,
};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_SDK_VERSION, D3D11CreateDeviceAndSwapChain,
    ID3D11Device, ID3D11DeviceContext,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020, DXGI_FORMAT_B8G8R8A8_UNORM,
    DXGI_FORMAT_R8G8B8A8_UNORM_SRGB, DXGI_FORMAT_R10G10B10A2_UNORM, DXGI_FORMAT_R16G16B16A16_FLOAT,
    DXGI_FORMAT_UNKNOWN, DXGI_MODE_DESC, DXGI_MODE_SCALING_UNSPECIFIED,
    DXGI_MODE_SCANLINE_ORDER_UNSPECIFIED, DXGI_RATIONAL, DXGI_SAMPLE_DESC,
};
use windows::Win32::Graphics::Dxgi::{
    DXGI_ERROR_WAS_STILL_DRAWING, DXGI_PRESENT, DXGI_PRESENT_DO_NOT_WAIT, DXGI_SWAP_CHAIN_DESC,
    DXGI_SWAP_CHAIN_FLAG, DXGI_SWAP_EFFECT_DISCARD, DXGI_USAGE_RENDER_TARGET_OUTPUT, IDXGIDevice1,
    IDXGISwapChain, IDXGISwapChain3,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{Interface, w};

fn main() {
    if let Err(error) = run() {
        eprintln!("dx11 target failed: {error}");
        std::process::exit(1);
    }
}

// Without DXGI_SWAP_CHAIN_FLAG_ALLOW_MODE_SWITCH fullscreen keeps the desktop's display mode.
const FLAGS: DXGI_SWAP_CHAIN_FLAG = DXGI_SWAP_CHAIN_FLAG(0);

fn flag(name: &str) -> bool {
    std::env::args().any(|arg| arg == name)
}

fn option(name: &str) -> Option<u32> {
    std::env::args()
        .skip_while(|arg| arg != name)
        .nth(1)
        .and_then(|value| value.parse().ok())
}

/// Standalone D3D11 app used as an external injection target. It never links the hook.
/// Usage: dx11_target [seconds] [--resize] [--borderless]   (--resize: ResizeBuffers to 960x540 at half time)
/// `--software N` goes on with a new swapchain on Windows' software adapter after N seconds, whose pictures
/// the engine cannot open; with `--new-window` in a new window. `--recreate` goes on with a new device and
/// swapchain on the same adapter at half time, with `--smaller` one of half the size.
/// `--fullscreen` is in exclusive fullscreen (`SetFullscreenState`, at the desktop's resolution) in the second
/// and the last quarter of the time.
/// `--still` shows one colour.
/// `--hdr` presents FP16 (scRGB), `--pq` 10-bit HDR10 (PQ, BT.2020); both with `--flip`.
fn run() -> Result<(), String> {
    let mut args = std::env::args().skip(1);
    let seconds: u64 = args
        .next()
        .and_then(|value| value.parse().ok())
        .unwrap_or(5);
    let resize = std::env::args().any(|arg| arg == "--resize");
    let sync_interval = u32::from(option("--fps").is_none());
    let software = option("--software").map(|after| Duration::from_secs(after.into()));
    let recreate = flag("--recreate");
    let fullscreen = flag("--fullscreen");
    let new_window = std::env::args().any(|arg| arg == "--new-window");
    if fullscreen {
        // Otherwise a scaled desktop reports a smaller size than it has.
        let _ = unsafe { SetProcessDPIAware() };
    }
    let mut window = create_window()?;
    let (mut swapchain, mut device, mut context) = create_swapchain(window, false, 1)?;
    let mut target_view = Some(render_target(&swapchain, &device)?);
    let duration = Duration::from_secs(seconds);
    let started = std::time::Instant::now();
    let mut frame = 0u32;
    let mut resized = false;
    let mut changed = false;
    let mut exclusive = false;
    let mut failed = None;
    let retry = std::env::args().any(|arg| arg == "--retry");
    let mut refused = 0u32;
    while started.elapsed() < duration {
        frame += 1;
        pump_messages();
        if resize && !resized && started.elapsed() >= duration / 2 {
            drop(target_view.take()); // ResizeBuffers requires all backbuffer references released
            unsafe { swapchain.ResizeBuffers(0, 960, 540, DXGI_FORMAT_UNKNOWN, FLAGS) }
                .map_err(|error| format!("ResizeBuffers failed: {error}"))?;
            target_view = Some(render_target(&swapchain, &device)?);
            resized = true;
        }
        let quarter = started.elapsed().as_millis() * 4 / duration.as_millis().max(1);
        if fullscreen && exclusive != (quarter % 2 == 1) {
            exclusive = !exclusive;
            drop(target_view.take());
            let state = unsafe { swapchain.SetFullscreenState(exclusive, None) };
            unsafe { swapchain.ResizeBuffers(0, 0, 0, DXGI_FORMAT_UNKNOWN, FLAGS) }
                .map_err(|error| format!("ResizeBuffers failed: {error}"))?;
            target_view = Some(render_target(&swapchain, &device)?);
            let mut now = Default::default();
            let _ = unsafe { swapchain.GetFullscreenState(Some(&mut now), None) };
            let size = unsafe { swapchain.GetDesc() }
                .map(|description| description.BufferDesc)
                .unwrap_or_default();
            eprintln!(
                "target fullscreen wanted={exclusive} is={} {}x{} screen={}x{} {state:?}",
                now.as_bool(),
                size.Width,
                size.Height,
                unsafe { GetSystemMetrics(SM_CXSCREEN) },
                unsafe { GetSystemMetrics(SM_CYSCREEN) },
            );
        }
        let due = software.or(recreate.then_some(duration / 2));
        if !changed && due.is_some_and(|after| started.elapsed() >= after) {
            let replacing = std::time::Instant::now();
            drop(target_view.take());
            if new_window {
                let _ = unsafe { DestroyWindow(window) };
                window = open_window()?;
            }
            if flag("--flip") {
                // A window has one flip-model swapchain at a time: the old one has to be gone first.
                unsafe {
                    context.ClearState();
                    context.Flush();
                }
                drop(swapchain);
            }
            let part = if flag("--smaller") { 2 } else { 1 };
            (swapchain, device, context) = create_swapchain(window, software.is_some(), part)?;
            target_view = Some(render_target(&swapchain, &device)?);
            changed = true;
            eprintln!(
                "target swapchain replaced in {} ms",
                replacing.elapsed().as_millis()
            );
        }
        // --fps N: exact source rate (use with --flip, which presents without vsync).
        if let Some(fps) = option("--fps") {
            let due = std::time::Duration::from_secs_f64(f64::from(frame) / f64::from(fps));
            while started.elapsed() < due {
                std::hint::spin_loop();
            }
        }
        let shade = if flag("--still") { 60 } else { frame % 120 } as f32 / 120.0;
        let view = target_view.as_ref().expect("render target exists");
        unsafe { context.ClearRenderTargetView(view, &[shade, 0.15, 0.35, 1.0]) };
        // --retry: does not wait for the queue of frames, but presents the same frame until it fits.
        let (interval, flags) = if retry {
            (1, DXGI_PRESENT_DO_NOT_WAIT)
        } else {
            (sync_interval, DXGI_PRESENT(0))
        };
        loop {
            let result = unsafe { swapchain.Present(interval, flags) };
            if result == DXGI_ERROR_WAS_STILL_DRAWING {
                refused += 1;
                std::thread::sleep(Duration::from_millis(1));
                continue;
            }
            if let Err(error) = result.ok() {
                failed.get_or_insert(error);
            }
            break;
        }
    }
    if exclusive {
        let _ = unsafe { swapchain.SetFullscreenState(false, None) };
    }
    eprintln!("target presents={frame} resized={resized} refused={refused}");
    if let Some(error) = failed {
        return Err(format!("Present failed: {error}"));
    }
    Ok(())
}

fn render_target(
    swapchain: &IDXGISwapChain,
    device: &ID3D11Device,
) -> Result<windows::Win32::Graphics::Direct3D11::ID3D11RenderTargetView, String> {
    let backbuffer =
        unsafe { swapchain.GetBuffer::<windows::Win32::Graphics::Direct3D11::ID3D11Texture2D>(0) }
            .map_err(|error| error.to_string())?;
    let mut view = None;
    unsafe { device.CreateRenderTargetView(&backbuffer, None, Some(&mut view)) }
        .map_err(|error| error.to_string())?;
    view.ok_or_else(|| "render target view creation failed".to_owned())
}

fn create_window() -> Result<HWND, String> {
    let instance = unsafe { GetModuleHandleW(None) }.map_err(|error| error.to_string())?;
    let class = WNDCLASSW {
        lpfnWndProc: Some(window_proc),
        hInstance: HINSTANCE(instance.0),
        lpszClassName: w!("LatchDx11Target"),
        ..Default::default()
    };
    if unsafe { RegisterClassW(&class) } == 0 {
        return Err("RegisterClassW failed".into());
    }
    open_window()
}

fn open_window() -> Result<HWND, String> {
    let instance = unsafe { GetModuleHandleW(None) }.map_err(|error| error.to_string())?;
    // --borderless: a popup covering the primary monitor, like a borderless-fullscreen game.
    let (style, x, y, width, height) = if std::env::args().any(|arg| arg == "--borderless") {
        let size = unsafe { (GetSystemMetrics(SM_CXSCREEN), GetSystemMetrics(SM_CYSCREEN)) };
        (WS_POPUP | WS_VISIBLE, 0, 0, size.0, size.1)
    } else {
        (WS_OVERLAPPEDWINDOW, CW_USEDEFAULT, CW_USEDEFAULT, 640, 360)
    };
    let window = unsafe {
        CreateWindowExW(
            WINDOW_EX_STYLE::default(),
            w!("LatchDx11Target"),
            w!("Latch D3D11 target"),
            style,
            x,
            y,
            width,
            height,
            None,
            None,
            Some(HINSTANCE(instance.0)),
            None,
        )
    }
    .map_err(|error| error.to_string())?;
    if window == HWND::default() {
        return Err("CreateWindowExW failed".into());
    }
    unsafe {
        let _ = ShowWindow(window, SW_SHOW);
    };
    Ok(window)
}

fn create_swapchain(
    window: HWND,
    software: bool,
    part: i32,
) -> Result<(IDXGISwapChain, ID3D11Device, ID3D11DeviceContext), String> {
    let (width, height) = if flag("--fullscreen") {
        unsafe { (GetSystemMetrics(SM_CXSCREEN), GetSystemMetrics(SM_CYSCREEN)) }
    } else {
        (640, 360)
    };
    let description = DXGI_SWAP_CHAIN_DESC {
        BufferDesc: DXGI_MODE_DESC {
            Width: (width / part) as u32,
            Height: (height / part) as u32,
            RefreshRate: DXGI_RATIONAL {
                Numerator: 60,
                Denominator: 1,
            },
            // --srgb exercises the hook's sRGB→UNORM shared-format mapping (RGBA order too).
            Format: if flag("--srgb") {
                DXGI_FORMAT_R8G8B8A8_UNORM_SRGB
            } else if flag("--hdr") {
                DXGI_FORMAT_R16G16B16A16_FLOAT
            } else if flag("--pq") {
                DXGI_FORMAT_R10G10B10A2_UNORM
            } else {
                DXGI_FORMAT_B8G8R8A8_UNORM
            },
            ScanlineOrdering: DXGI_MODE_SCANLINE_ORDER_UNSPECIFIED,
            Scaling: DXGI_MODE_SCALING_UNSPECIFIED,
        },
        // --msaa exercises the hook's ResolveSubresource path.
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: if std::env::args().any(|arg| arg == "--msaa") {
                4
            } else {
                1
            },
            Quality: 0,
        },
        BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
        BufferCount: 2,
        OutputWindow: window,
        Windowed: true.into(),
        // --flip: the swapchain model borderless games use.
        SwapEffect: if std::env::args().any(|arg| arg == "--flip") {
            windows::Win32::Graphics::Dxgi::DXGI_SWAP_EFFECT_FLIP_DISCARD
        } else {
            DXGI_SWAP_EFFECT_DISCARD
        },
        Flags: FLAGS.0 as u32,
    };
    let levels = [D3D_FEATURE_LEVEL_11_0];
    let mut swapchain = None;
    let mut device = None;
    let mut context = None;
    let mut feature_level = D3D_FEATURE_LEVEL_11_0;
    unsafe {
        D3D11CreateDeviceAndSwapChain(
            None::<&windows::Win32::Graphics::Dxgi::IDXGIAdapter>,
            if software {
                D3D_DRIVER_TYPE_WARP
            } else {
                D3D_DRIVER_TYPE_HARDWARE
            },
            Default::default(),
            D3D11_CREATE_DEVICE_BGRA_SUPPORT,
            Some(&levels),
            D3D11_SDK_VERSION,
            Some(&description),
            Some(&mut swapchain),
            Some(&mut device),
            Some(&mut feature_level),
            Some(&mut context),
        )
        .map_err(|error| error.to_string())?;
    }
    let swapchain: IDXGISwapChain =
        swapchain.ok_or_else(|| "swapchain creation returned no swapchain".to_owned())?;
    if flag("--retry") {
        // Room for one frame: the next one is refused until that is shown.
        let set = swapchain
            .cast::<IDXGISwapChain3>()
            .and_then(|swapchain| unsafe { swapchain.GetDevice::<IDXGIDevice1>() })
            .and_then(|device| unsafe { device.SetMaximumFrameLatency(1) });
        if let Err(error) = set {
            eprintln!("target: frame latency not set: {error}");
        }
    }
    if flag("--pq") {
        let set = swapchain
            .cast::<IDXGISwapChain3>()
            .and_then(|swapchain| unsafe {
                swapchain.SetColorSpace1(DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020)
            });
        if let Err(error) = set {
            eprintln!("target: HDR10 colour space not set: {error}");
        }
    }
    Ok((
        swapchain,
        device.ok_or_else(|| "swapchain creation returned no device".to_owned())?,
        context.ok_or_else(|| "swapchain creation returned no context".to_owned())?,
    ))
}

fn pump_messages() {
    let mut message = MSG::default();
    while unsafe { PeekMessageW(&mut message, None, 0, 0, PM_REMOVE) }.0 != 0 {
        unsafe {
            let _ = TranslateMessage(&message);
            DispatchMessageW(&message);
        }
    }
}

unsafe extern "system" fn window_proc(
    window: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if message == WM_DESTROY {
        unsafe { PostQuitMessage(0) };
        return LRESULT(0);
    }
    unsafe { DefWindowProcW(window, message, wparam, lparam) }
}
