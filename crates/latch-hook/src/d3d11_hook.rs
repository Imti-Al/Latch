//! Injected x64 D3D11 capture hook.
//!
//! DllMain only spawns an init thread (loader-lock safe). The init thread finds the DXGI
//! `Present`/`Present1` entry points through a throwaway swapchain, releases it, and detours
//! them with MinHook. The game's real swapchain is attached lazily on its first presented frame,
//! so the dummy swapchain is never retained.
//!
//! The Present path never blocks: try-lock, throttle, copy, the original Present, then release,
//! zero-timeout acquire of the other slot, flush, publish, signal. The mutex calls submit whatever
//! the game has recorded: in front of Present they split its frame. No backbuffer
//! reference outlives a Present call, so `ResizeBuffers` needs no detour; a size/format/device
//! change is detected on the next captured frame and the shared slots are rebuilt under a new
//! generation.
#![allow(unsafe_op_in_unsafe_fn)]

use std::ffi::c_void;
use std::sync::atomic::{AtomicPtr, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Mutex, OnceLock};

use latch_shared::FramePacer;
use minhook::MinHook;
use windows::Win32::Foundation::{HANDLE, HINSTANCE, HMODULE};
use windows::Win32::Graphics::Direct3D::{
    D3D_DRIVER_TYPE, D3D_DRIVER_TYPE_HARDWARE, D3D_FEATURE_LEVEL, D3D_FEATURE_LEVEL_11_0,
};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BIND_SHADER_RESOURCE, D3D11_QUERY_DATA_TIMESTAMP_DISJOINT, D3D11_QUERY_DESC,
    D3D11_QUERY_TIMESTAMP, D3D11_QUERY_TIMESTAMP_DISJOINT, D3D11_RESOURCE_MISC_SHARED_KEYEDMUTEX,
    D3D11_RESOURCE_MISC_SHARED_NTHANDLE, D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC,
    D3D11_USAGE_DEFAULT, ID3D11Device, ID3D11DeviceContext, ID3D11Query, ID3D11Texture2D,
};
use windows::Win32::Graphics::Direct3D12::ID3D12Device;
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_B8G8R8A8_UNORM_SRGB,
    DXGI_FORMAT_R8G8B8A8_UNORM, DXGI_FORMAT_R8G8B8A8_UNORM_SRGB, DXGI_FORMAT_R10G10B10A2_UNORM,
    DXGI_FORMAT_R16G16B16A16_FLOAT, DXGI_MODE_DESC, DXGI_SAMPLE_DESC,
};
use windows::Win32::Graphics::Dxgi::{
    DXGI_ERROR_WAS_STILL_DRAWING, DXGI_SWAP_CHAIN_DESC, DXGI_SWAP_EFFECT_DISCARD,
    DXGI_USAGE_RENDER_TARGET_OUTPUT, IDXGISwapChain, IDXGISwapChain1,
};
use windows::Win32::System::LibraryLoader::{
    DisableThreadLibraryCalls, GetModuleHandleW, GetProcAddress, LoadLibraryW,
};
use windows::Win32::System::SystemServices::DLL_PROCESS_ATTACH;
use windows::Win32::System::Threading::{
    CreateThread, GetCurrentThread, SetEvent, THREAD_CREATION_FLAGS,
};
use windows::Win32::System::WindowsProgramming::QueryThreadCycleTime;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, RegisterClassW, WINDOW_EX_STYLE, WNDCLASSW,
    WS_OVERLAPPEDWINDOW,
};
use windows::core::{BOOL, HRESULT, Interface, s, w};

use crate::d3d12_hook;
use crate::{ProducerSharedTexture, SlotState, acquire, release};

// Names carry the hooked process id: one block per game, so a hooked game that is still running
// never shares (or sizes) the block of the next one.
pub fn control_name(pid: u32) -> String {
    format!(r"Local\LatchCapture-{pid}")
}

pub fn event_name(pid: u32) -> String {
    format!(r"Local\LatchCaptureEvent-{pid}")
}
pub const ABI_VERSION: u32 = 6;
pub const GPU_SAMPLES: usize = 4096;
/// Engine-selected diagnostic modes (0 = production). All keep the ownership protocol valid.
pub const EXP_PREFLUSH: u32 = 1; // Flush() before the copy
pub const EXP_COPY_ONLY: u32 = 3; // copy to a private texture + Flush, nothing published
pub const EXP_SYNC_ONLY: u32 = 4; // the handoff, no copy
pub const EXP_COPY_NOFLUSH: u32 = 6; // as EXP_COPY_ONLY without the Flush
const QUERY_SETS: usize = 8;
pub const PERF_SAMPLES: usize = 8192;
pub const PERF_CAPTURED: u32 = 1;
pub const PERF_LOCK_BUSY: u32 = 2;
pub const PERF_NO_SLOT: u32 = 4;

/// One presented frame; durations in 100 ns. Written only while the engine sets `perf_enabled`.
#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct PerfSample {
    /// QPC at detour entry.
    pub entry: i64,
    /// Everything the hook did before calling the original Present.
    pub hook: u32,
    pub acquire: u32,
    pub copy: u32,
    pub release: u32,
    pub flush: u32,
    /// Time inside the original Present.
    pub original: u32,
    pub flags: u32,
    /// Raw AcquireSync result, slot used, and 100 ns since that slot was last captured into.
    pub acquire_code: u32,
    pub slot: u32,
    pub idle: u32,
    /// Thread CPU cycles (not wall time) spent in the acquire call and in the whole hook.
    pub acquire_cycles: u32,
    pub hook_cycles: u32,
    /// Time spent in the experimental pre-acquire Flush.
    pub preflush: u32,
}

/// GPU-side timing of one captured frame, from timestamp queries read back later (100 ns).
#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct GpuSample {
    /// Matches PerfSample::entry.
    pub entry: i64,
    /// GPU time between before-AcquireSync and after-AcquireSync: a queue stall if large.
    pub acquire_wait: u32,
    pub copy: u32,
    pub release: u32,
    /// 1 = timestamps were disjoint (unusable).
    pub flags: u32,
}
pub const FREE: u64 = 0;
pub const READY: u64 = 1;
pub const WAIT_ABANDONED_CODE: u32 = 0x80;
pub const WAIT_TIMEOUT_CODE: u32 = 0x102;

pub(crate) const MAX_SLOT_TIMEOUTS: u8 = 3;
pub(crate) const RETRY_100NS: i64 = 10_000_000;
const PRESENT_INDEX: usize = 8;
const PRESENT1_INDEX: usize = 22;
const DXGI_PRESENT_TEST: u32 = 1;

#[repr(C)]
pub struct SharedControl {
    pub abi_version: u32,
    /// Engine-owned: nonzero pauses capture (no slot is touched).
    pub stop: u32,
    pub slots: [crate::SharedSlotDescriptor; 2],
    pub dropped: u64,
    pub faults: u32,
    /// Last failing HRESULT/wait code, for engine diagnostics.
    pub last_error: u32,
    /// Failing step of the last shared-texture build (see `create_shared_texture_stepped`).
    pub last_step: u32,
    pub last_width: u32,
    pub last_height: u32,
    pub last_format: u32,
    /// Diagnostics: the game device's feature level and HRESULTs (0 = accepted) for a plain
    /// texture, an NT-handle-only texture, and a keyed-mutex-only texture of the same size/format.
    pub feature_level: u32,
    pub probe_plain: u32,
    pub probe_nt_handle: u32,
    pub probe_keyed_mutex: u32,
    pub perf_enabled: u32,
    /// Total samples written; the ring index is head % PERF_SAMPLES.
    pub perf_head: u32,
    pub perf: [PerfSample; PERF_SAMPLES],
    pub experiment: u32,
    /// Thread cycles per microsecond x1000, calibrated when the hook installs.
    pub cycles_per_us_milli: u32,
    pub gpu_head: u32,
    pub gpu: [GpuSample; GPU_SAMPLES],
}

impl SharedControl {
    pub fn perf_enabled_flag(&self) -> &AtomicU32 {
        unsafe { &*(&self.perf_enabled as *const u32 as *const AtomicU32) }
    }

    pub fn experiment_value(&self) -> u32 {
        unsafe { &*(&self.experiment as *const u32 as *const AtomicU32) }.load(Ordering::Relaxed)
    }

    pub fn gpu_head_counter(&self) -> &AtomicU32 {
        unsafe { &*(&self.gpu_head as *const u32 as *const AtomicU32) }
    }

    pub fn perf_head_counter(&self) -> &AtomicU32 {
        unsafe { &*(&self.perf_head as *const u32 as *const AtomicU32) }
    }

    pub fn stop_flag(&self) -> &AtomicU32 {
        unsafe { &*(&self.stop as *const u32 as *const AtomicU32) }
    }

    pub fn dropped_counter(&self) -> &AtomicU64 {
        unsafe { &*(&self.dropped as *const u64 as *const AtomicU64) }
    }

    pub fn faults_counter(&self) -> &AtomicU32 {
        unsafe { &*(&self.faults as *const u32 as *const AtomicU32) }
    }

    pub fn last_error_code(&self) -> &AtomicU32 {
        unsafe { &*(&self.last_error as *const u32 as *const AtomicU32) }
    }
}

struct Capture {
    swapchain: usize,
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    slots: [ProducerSharedTexture; 2],
    width: u32,
    height: u32,
    source_format: DXGI_FORMAT,
    shared_format: DXGI_FORMAT,
    last_capture: i64,
    timeouts: [u8; 2],
    /// QPC of the last capture into each slot (perf only).
    last_use: [i64; 2],
    queries: Vec<QuerySet>,
    queries_tried: bool,
    /// Slot copied into before Present, with its timestamp: handed over after Present.
    unreleased: Option<(usize, i64)>,
    /// Slot whose mutex is already held for the next captured frame.
    held: Option<usize>,
    /// Diagnostic copy target. A keyed-mutex texture cannot be used: the runtime silently drops
    /// copies into it while unowned.
    scratch: Option<ID3D11Texture2D>,
}

struct QuerySet {
    disjoint: ID3D11Query,
    stamps: [ID3D11Query; 4],
    entry: i64,
    pending: bool,
}

struct Hook {
    pacer: Option<FramePacer>,
    capture: Option<Capture>,
    generation: u64,
    sequence: u64,
    retry_after: i64,
}

// Only touched under HOOK's mutex from whichever thread presents.
unsafe impl Send for Hook {}

pub(crate) static SESSION: OnceLock<crate::ProducerSession> = OnceLock::new();
static HOOK: Mutex<Hook> = Mutex::new(Hook {
    pacer: None,
    capture: None,
    generation: 0,
    sequence: 0,
    retry_after: 0,
});
static ORIGINAL_PRESENT: AtomicPtr<c_void> = AtomicPtr::new(std::ptr::null_mut());
static ORIGINAL_PRESENT1: AtomicPtr<c_void> = AtomicPtr::new(std::ptr::null_mut());

type PresentFn = unsafe extern "system" fn(*mut c_void, u32, u32) -> HRESULT;
type Present1Fn = unsafe extern "system" fn(*mut c_void, u32, u32, *const c_void) -> HRESULT;
type CreateDeviceSwapChainFn = unsafe extern "system" fn(
    *mut c_void,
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

#[unsafe(no_mangle)]
pub extern "C" fn latch_hook_abi_version() -> u32 {
    ABI_VERSION
}

/// Loader-lock safe: no allocation, COM or D3D here; just hand off to a new thread.
#[unsafe(no_mangle)]
pub unsafe extern "system" fn DllMain(module: HINSTANCE, reason: u32, _: *mut c_void) -> BOOL {
    if reason == DLL_PROCESS_ATTACH {
        let _ = DisableThreadLibraryCalls(HMODULE(module.0));
        // The producer library is also linked into latch_vk_layer.dll. Its copy of this exported
        // entry point must stay inert rather than installing the DXGI hook in every Vulkan app.
        let is_hook_dll =
            GetModuleHandleW(w!("latch_hook.dll")).is_ok_and(|hook| hook.0 == module.0);
        if !is_hook_dll {
            return BOOL(1);
        }
        // shortcut: the DLL is never unloaded (FreeLibrary with live detours is unsafe);
        // the engine pauses capture through `stop` instead.
        let _ = CreateThread(
            None,
            0,
            Some(init_thread),
            None,
            THREAD_CREATION_FLAGS(0),
            None,
        );
    }
    BOOL(1)
}

unsafe extern "system" fn init_thread(_: *mut c_void) -> u32 {
    match install() {
        Ok(()) => {
            crate::monitor::serve();
            0
        }
        Err(error) => {
            if let Some(session) = SESSION.get() {
                (*session.control())
                    .last_error_code()
                    .store(0xE000_0001, Ordering::Release);
            }
            let _ = error;
            1
        }
    }
}

unsafe fn install() -> Result<(), String> {
    let session = crate::ProducerSession::open()?;
    // Calibrate thread cycles against QPC so the engine can turn cycles into microseconds.
    let (cycles_start, qpc_start) = (thread_cycles(), qpc_100ns());
    while qpc_100ns() - qpc_start < 30_000 {}
    let elapsed_us = (qpc_100ns() - qpc_start) as f64 / 10.0;
    (*session.control()).cycles_per_us_milli =
        ((thread_cycles() - cycles_start) as f64 / elapsed_us * 1000.0) as u32;
    let _ = SESSION.set(session);
    crate::create_frame_ring();
    // Wait (off the game's threads) until the game has loaded D3D11, D3D12 (a D3D12-only game
    // never loads d3d11.dll) or OpenGL; bounded at 60 s.
    let loaded = |name| GetModuleHandleW(name).is_ok();
    for _ in 0..600 {
        if loaded(w!("d3d11.dll")) || loaded(w!("d3d12.dll")) || loaded(w!("opengl32.dll")) {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    let opengl = loaded(w!("opengl32.dll"));
    // An OpenGL-only process gets no DXGI/D3D12 detours: it would otherwise have d3d11.dll and
    // d3d12.dll loaded into it only to hook swapchains it never creates.
    if loaded(w!("d3d11.dll")) || loaded(w!("d3d12.dll")) || !opengl {
        let (present, present1) = dxgi_entry_points()?;
        MinHook::create_hook(present, present_detour as *mut c_void)
            .map(|original| ORIGINAL_PRESENT.store(original, Ordering::Release))
            .map_err(|error| format!("Present hook: {error:?}"))?;
        if let Some(present1) = present1 {
            MinHook::create_hook(present1, present1_detour as *mut c_void)
                .map(|original| ORIGINAL_PRESENT1.store(original, Ordering::Release))
                .map_err(|error| format!("Present1 hook: {error:?}"))?;
        }
        // D3D12 discovery is optional: an old GPU/OS must not disable the existing D3D11 hook.
        if let Err(error) = d3d12_hook::install() {
            eprintln!("D3D12 hook unavailable: {error}");
        }
    }
    if opengl {
        // Optional as well: a failure here must not disable a D3D hook installed above.
        if let Err(error) = crate::gl_hook::install() {
            eprintln!("OpenGL hook unavailable: {error}");
        }
    }
    MinHook::enable_all_hooks().map_err(|error| format!("enable hooks: {error:?}"))
}

/// Present/Present1 live in dxgi.dll's swapchain vtable, shared by every swapchain of that class.
unsafe fn dxgi_entry_points() -> Result<(*mut c_void, Option<*mut c_void>), String> {
    let class = w!("LatchHookDummy");
    let instance = GetModuleHandleW(None).map_err(|error| error.to_string())?;
    let window_class = WNDCLASSW {
        lpfnWndProc: Some(dummy_window_proc),
        hInstance: HINSTANCE(instance.0),
        lpszClassName: class,
        ..Default::default()
    };
    RegisterClassW(&window_class);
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
        let description = DXGI_SWAP_CHAIN_DESC {
            BufferDesc: DXGI_MODE_DESC {
                Width: 64,
                Height: 64,
                Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                ..Default::default()
            },
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
            BufferCount: 1,
            OutputWindow: window,
            Windowed: true.into(),
            SwapEffect: DXGI_SWAP_EFFECT_DISCARD,
            Flags: 0,
        };
        let mut swapchain = None;
        let d3d11 = LoadLibraryW(w!("d3d11.dll")).map_err(|error| error.to_string())?;
        let create = GetProcAddress(d3d11, s!("D3D11CreateDeviceAndSwapChain"))
            .ok_or("D3D11CreateDeviceAndSwapChain not found")?;
        let create = std::mem::transmute::<_, CreateDeviceSwapChainFn>(create);
        create(
            std::ptr::null_mut(),
            D3D_DRIVER_TYPE_HARDWARE,
            HMODULE::default(),
            0,
            [D3D_FEATURE_LEVEL_11_0].as_ptr(),
            1,
            D3D11_SDK_VERSION,
            &description,
            &mut swapchain,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        )
        .ok()
        .map_err(|error| error.to_string())?;
        let swapchain: IDXGISwapChain =
            swapchain.ok_or_else(|| "dummy swapchain was not created".to_owned())?;
        let vtable = *(swapchain.as_raw() as *const *const *mut c_void);
        let present = *vtable.add(PRESENT_INDEX);
        let present1 = swapchain.cast::<IDXGISwapChain1>().ok().map(|swapchain1| {
            let vtable = *(swapchain1.as_raw() as *const *const *mut c_void);
            *vtable.add(PRESENT1_INDEX)
        });
        Ok((present, present1))
    })();
    let _ = DestroyWindow(window);
    result
}

unsafe extern "system" fn dummy_window_proc(
    window: windows::Win32::Foundation::HWND,
    message: u32,
    wparam: windows::Win32::Foundation::WPARAM,
    lparam: windows::Win32::Foundation::LPARAM,
) -> windows::Win32::Foundation::LRESULT {
    DefWindowProcW(window, message, wparam, lparam)
}

unsafe extern "system" fn present_detour(this: *mut c_void, sync: u32, flags: u32) -> HRESULT {
    let original = ORIGINAL_PRESENT.load(Ordering::Acquire);
    let original = std::mem::transmute::<*mut c_void, PresentFn>(original);
    if flags & DXGI_PRESENT_TEST != 0 {
        return original(this, sync, flags);
    }
    timed(this, || original(this, sync, flags))
}

/// Swapchains whose last present was refused with `DXGI_ERROR_WAS_STILL_DRAWING`: the game will
/// present the same frame again. One that is freed instead costs the next one at its address the
/// picture and the capture of a single frame.
struct Refused([AtomicUsize; 4]);

static REFUSED: Refused = Refused([const { AtomicUsize::new(0) }; 4]);
/// What was done to the refused frame, in the free bits of the swapchain's address.
const OF_MAIN: usize = 1;
const HAS_PICTURE: usize = 2;

impl Refused {
    /// The bits of this swapchain, which is forgotten.
    fn take(&self, swapchain: usize) -> Option<usize> {
        self.0.iter().find_map(|entry| {
            let value = entry.load(Ordering::Relaxed);
            let bits = value ^ swapchain;
            (value != 0 && bits <= (OF_MAIN | HAS_PICTURE)).then(|| {
                entry.store(0, Ordering::Relaxed);
                bits
            })
        })
    }

    fn put(&self, swapchain: usize, bits: usize) {
        let (free, value) = (Ordering::Relaxed, swapchain | bits);
        let mut entries = self.0.iter();
        if !entries.any(|entry| entry.compare_exchange(0, value, free, free).is_ok()) {
            self.0[0].store(value, free);
        }
    }
}

/// Runs the capture work then the original call, recording timings if the engine asked for them.
unsafe fn timed(this: *mut c_void, original: impl FnOnce() -> HRESULT) -> HRESULT {
    let mut sample = PerfSample {
        entry: qpc_100ns(),
        ..Default::default()
    };
    let cycles_entry = thread_cycles();
    // A frame that is presented again is counted already. If it has the monitor's picture, that must
    // not be drawn twice or get into a recording.
    // shortcut: a game that renders a new frame instead shows it without the picture; compare the
    // buffer's content if one does.
    let again = REFUSED.take(this as usize);
    let main = match again {
        Some(bits) => bits & OF_MAIN != 0,
        None => crate::frame_presented(this as u64, sample.entry, || describe(this)),
    };
    let mut drawn = again.is_some_and(|bits| bits & HAS_PICTURE != 0);
    if !drawn {
        on_present(this, &mut sample);
        drawn = crate::monitor::on_present(this, main);
    }
    sample.hook_cycles = (thread_cycles() - cycles_entry) as u32;
    let before = qpc_100ns();
    let result = original();
    let after = qpc_100ns();
    if result == DXGI_ERROR_WAS_STILL_DRAWING {
        let main = if main { OF_MAIN } else { 0 };
        let picture = if drawn { HAS_PICTURE } else { 0 };
        REFUSED.put(this as usize, main | picture);
    }
    d3d12_hook::after_call(result);
    after_present(this, &mut sample);
    if let Some(session) = SESSION.get() {
        let control = session.control();
        if (*control).perf_enabled_flag().load(Ordering::Relaxed) != 0 {
            sample.hook = (before - sample.entry + qpc_100ns() - after) as u32;
            sample.original = (after - before) as u32;
            let head = (*control).perf_head_counter().load(Ordering::Relaxed);
            let slot = std::ptr::addr_of_mut!((*control).perf)
                .cast::<PerfSample>()
                .add(head as usize % PERF_SAMPLES);
            std::ptr::write_volatile(slot, sample);
            (*control)
                .perf_head_counter()
                .store(head.wrapping_add(1), Ordering::Release);
        }
    }
    result
}

unsafe fn describe(this: *mut c_void) -> crate::Described {
    let Some(swapchain) = IDXGISwapChain::from_raw_borrowed(&this) else {
        return crate::Presenter::default().into();
    };
    let description = swapchain.GetDesc().unwrap_or_default();
    let size = description.BufferDesc;
    let api = if swapchain.GetDevice::<ID3D11Device>().is_ok() {
        crate::API_D3D11
    } else if swapchain.GetDevice::<ID3D12Device>().is_ok() {
        crate::API_D3D12
    } else {
        0
    };
    crate::Described {
        presenter: crate::Presenter {
            api,
            width: size.Width,
            height: size.Height,
        },
        window: description.OutputWindow.0 as u64,
    }
}

unsafe extern "system" fn present1_detour(
    this: *mut c_void,
    sync: u32,
    flags: u32,
    parameters: *const c_void,
) -> HRESULT {
    let original = ORIGINAL_PRESENT1.load(Ordering::Acquire);
    let original = std::mem::transmute::<*mut c_void, Present1Fn>(original);
    if flags & DXGI_PRESENT_TEST != 0 {
        return original(this, sync, flags, parameters);
    }
    timed(this, || original(this, sync, flags, parameters))
}

unsafe fn on_present(this: *mut c_void, sample: &mut PerfSample) {
    let Some(session) = SESSION.get() else {
        return;
    };
    let control = &mut *session.control();
    // Never wait: a concurrent Present on another thread simply skips this recorder frame.
    let Ok(mut hook) = HOOK.try_lock() else {
        sample.flags |= PERF_LOCK_BUSY;
        return;
    };
    let hook = &mut *hook;
    let now = qpc_100ns();
    if now < hook.retry_after {
        return;
    }
    let Some(stamp) = crate::select_frame(control, &mut hook.pacer, now) else {
        return;
    };
    if let Some(capture) = &hook.capture {
        // shortcut: follow one swapchain; switch only after the attached one is idle for 1 s
        // (device reset / window recreation). Pick-the-largest selection can come later.
        if capture.swapchain != this as usize {
            if now - capture.last_capture < RETRY_100NS {
                return;
            }
            hook.capture = None;
        }
    }
    if let Err(code) = capture_frame(hook, control, session.event(), this, now, stamp, sample) {
        // Fault: drop this generation; slots are rebuilt with a new generation after a backoff.
        control.faults_counter().fetch_add(1, Ordering::Relaxed);
        control.last_error_code().store(code, Ordering::Release);
        hook.capture = None;
        hook.retry_after = now + RETRY_100NS;
        let _ = SetEvent(session.event());
    }
}

/// Hands over the slot copied into before this Present. The game's commands have just been
/// submitted, so the mutex calls do not push out a half-recorded frame.
unsafe fn after_present(this: *mut c_void, sample: &mut PerfSample) {
    let Some(session) = SESSION.get() else {
        return;
    };
    // Never wait; a busy hook hands the slot over after a later Present.
    let Ok(mut hook) = HOOK.try_lock() else {
        return;
    };
    let hook = &mut *hook;
    let Some(capture) = hook
        .capture
        .as_mut()
        .filter(|capture| capture.swapchain == this as usize)
    else {
        return;
    };
    let Some((index, stamp)) = capture.unreleased.take() else {
        return;
    };
    let control = &mut *session.control();
    let start = qpc_100ns();
    let released = release(&capture.slots[index].mutex, READY);
    sample.release = (qpc_100ns() - start) as u32;
    if released != 0 {
        control.faults_counter().fetch_add(1, Ordering::Relaxed);
        control.last_error_code().store(released, Ordering::Release);
        hook.capture = None;
        hook.retry_after = start + RETRY_100NS;
        let _ = SetEvent(session.event());
        return;
    }
    let next = 1 - index;
    if control.slots[next].transition(SlotState::Free, SlotState::Writing) {
        if acquire(&capture.slots[next].mutex, FREE, 0) == 0 {
            capture.held = Some(next);
        } else {
            // Not owned: the next captured frame tries again and counts the timeout.
            control.slots[next].transition(SlotState::Writing, SlotState::Free);
        }
    }
    let flush = qpc_100ns();
    capture.context.Flush();
    sample.flush = (qpc_100ns() - flush) as u32;
    // The engine faults every slot when it takes over from another one: leave those for a rebuild.
    if control.slots[index].current_state() == SlotState::Writing {
        crate::publish_slot(control, session.event(), index, &mut hook.sequence, stamp);
    }
}

unsafe fn capture_frame(
    hook: &mut Hook,
    control: &mut SharedControl,
    event: HANDLE,
    this: *mut c_void,
    now: i64,
    stamp: i64,
    sample: &mut PerfSample,
) -> Result<(), u32> {
    let swapchain = IDXGISwapChain::from_raw_borrowed(&this).ok_or(0xE000_0002u32)?;
    let backbuffer = match swapchain.GetBuffer::<ID3D11Texture2D>(0) {
        Ok(backbuffer) => backbuffer,
        Err(_) => {
            // D3D12 is produced beside this path; other DXGI APIs retain their original fault.
            hook.capture = None;
            return d3d12_hook::capture_frame(
                control,
                event,
                this,
                now,
                stamp,
                sample,
                &mut hook.generation,
                &mut hook.sequence,
            );
        }
    };
    let mut description = D3D11_TEXTURE2D_DESC::default();
    backbuffer.GetDesc(&mut description);
    let device = backbuffer
        .GetDevice()
        .map_err(|error| error.code().0 as u32)?;
    let current = hook.capture.as_ref().is_some_and(|capture| {
        capture.swapchain == this as usize
            && capture.width == description.Width
            && capture.height == description.Height
            && capture.source_format == description.Format
            && capture.device.as_raw() == device.as_raw()
    });
    if !current {
        d3d12_hook::reset();
        hook.capture = None;
        hook.generation += 1;
        hook.capture = Some(build(hook.generation, control, this, device, &description)?);
    }
    let capture = hook.capture.as_mut().expect("capture was built");
    capture.last_capture = now;
    if capture.unreleased.is_some() {
        // The hook was busy after the last captured Present: this one hands the slot over first.
        return Ok(());
    }
    let held = capture.held.take();
    let index = match held {
        Some(index) if control.slots[index].current_state() == SlotState::Writing => index,
        Some(_) => return Err(0xE000_0005),
        None => match crate::claim_slot(control)? {
            Some(index) => index,
            None => {
                sample.flags |= PERF_NO_SLOT;
                return Ok(());
            }
        },
    };
    let perf = control.perf_enabled_flag().load(Ordering::Relaxed) != 0;
    let experiment = control.experiment_value();
    if perf && !capture.queries_tried {
        capture.queries_tried = true;
        capture.queries = create_queries(&capture.device);
    }
    if perf {
        poll_gpu(capture, control);
    }
    let query = if perf {
        capture.queries.iter().position(|set| !set.pending)
    } else {
        None
    };
    let slot = &capture.slots[index];
    sample.slot = index as u32;
    if perf {
        let last = capture.last_use[index];
        sample.idle = if last > 0 {
            (now - last).clamp(0, u32::MAX as i64) as u32
        } else {
            0
        };
        capture.last_use[index] = now;
    }
    let mut mark = qpc_100ns();
    let mut lap = || {
        let now = qpc_100ns();
        let elapsed = (now - mark) as u32;
        mark = now;
        elapsed
    };
    let stamp_gpu = |which: usize| {
        if let Some(set) = query {
            capture.context.End(&capture.queries[set].stamps[which]);
        }
    };
    let copy_backbuffer = || {
        if description.SampleDesc.Count > 1 {
            capture.context.ResolveSubresource(
                &slot.texture,
                0,
                &backbuffer,
                0,
                capture.shared_format,
            );
        } else {
            capture.context.CopyResource(&slot.texture, &backbuffer);
        }
    };

    if experiment == EXP_COPY_ONLY || experiment == EXP_COPY_NOFLUSH {
        // Diagnostic: the GPU copy with no keyed mutex and nothing published.
        if held.is_some() {
            let _ = release(&slot.mutex, FREE);
        }
        control.slots[index].set_state(SlotState::Free);
        if capture.scratch.is_none() {
            let scratch_description = D3D11_TEXTURE2D_DESC {
                Width: capture.width,
                Height: capture.height,
                MipLevels: 1,
                ArraySize: 1,
                Format: capture.shared_format,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                Usage: D3D11_USAGE_DEFAULT,
                BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
                CPUAccessFlags: 0,
                MiscFlags: 0,
            };
            capture
                .device
                .CreateTexture2D(&scratch_description, None, Some(&mut capture.scratch))
                .map_err(|error| error.code().0 as u32)?;
        }
        let scratch = capture.scratch.as_ref().ok_or(0xE000_0006u32)?;
        if let Some(set) = query {
            capture.context.Begin(&capture.queries[set].disjoint);
        }
        stamp_gpu(0);
        stamp_gpu(1);
        if description.SampleDesc.Count > 1 {
            capture
                .context
                .ResolveSubresource(scratch, 0, &backbuffer, 0, capture.shared_format);
        } else {
            capture.context.CopyResource(scratch, &backbuffer);
        }
        sample.copy = lap();
        stamp_gpu(2);
        stamp_gpu(3);
        if let Some(set) = query {
            capture.context.End(&capture.queries[set].disjoint);
            capture.queries[set].entry = sample.entry;
            capture.queries[set].pending = true;
        }
        if experiment == EXP_COPY_ONLY {
            capture.context.Flush();
        }
        sample.flush = lap();
        sample.flags |= PERF_CAPTURED;
        return Ok(());
    }
    if experiment == EXP_PREFLUSH {
        capture.context.Flush();
        sample.preflush = lap();
    }
    if let Some(set) = query {
        capture.context.Begin(&capture.queries[set].disjoint);
    }
    stamp_gpu(0);
    let cycles_before = if perf { thread_cycles() } else { 0 };
    let acquired = if held.is_some() {
        0
    } else {
        acquire(&slot.mutex, FREE, 0)
    };
    if perf {
        sample.acquire_cycles = (thread_cycles() - cycles_before) as u32;
        sample.acquire_code = acquired;
    }
    sample.acquire = lap();
    stamp_gpu(1);
    match acquired {
        0 => capture.timeouts[index] = 0,
        WAIT_TIMEOUT_CODE => {
            // Not owned: never ReleaseSync. Bounded: repeated timeouts fault the generation.
            control.slots[index].set_state(SlotState::Free);
            control.dropped_counter().fetch_add(1, Ordering::Relaxed);
            capture.timeouts[index] += 1;
            return if capture.timeouts[index] >= MAX_SLOT_TIMEOUTS {
                Err(WAIT_TIMEOUT_CODE)
            } else {
                Ok(())
            };
        }
        code => return Err(code),
    }
    if experiment != EXP_SYNC_ONLY {
        copy_backbuffer();
    }
    sample.copy = lap();
    stamp_gpu(2);
    drop(backbuffer);
    if let Some(set) = query {
        stamp_gpu(3);
        capture.context.End(&capture.queries[set].disjoint);
        capture.queries[set].entry = sample.entry;
        capture.queries[set].pending = true;
    }
    sample.flags |= PERF_CAPTURED;
    capture.unreleased = Some((index, stamp));
    Ok(())
}

unsafe fn thread_cycles() -> u64 {
    let mut cycles = 0;
    let _ = QueryThreadCycleTime(GetCurrentThread(), &mut cycles);
    cycles
}

unsafe fn create_queries(device: &ID3D11Device) -> Vec<QuerySet> {
    let make = |kind| {
        let description = D3D11_QUERY_DESC {
            Query: kind,
            MiscFlags: 0,
        };
        let mut query = None;
        device.CreateQuery(&description, Some(&mut query)).ok()?;
        query
    };
    (0..QUERY_SETS)
        .filter_map(|_| {
            Some(QuerySet {
                disjoint: make(D3D11_QUERY_TIMESTAMP_DISJOINT)?,
                stamps: [
                    make(D3D11_QUERY_TIMESTAMP)?,
                    make(D3D11_QUERY_TIMESTAMP)?,
                    make(D3D11_QUERY_TIMESTAMP)?,
                    make(D3D11_QUERY_TIMESTAMP)?,
                ],
                entry: 0,
                pending: false,
            })
        })
        .collect()
}

/// Non-blocking read (`D3D11_ASYNC_GETDATA_DONOTFLUSH`); the wrapper cannot tell S_FALSE from S_OK.
unsafe fn query_ready(
    context: &ID3D11DeviceContext,
    query: &ID3D11Query,
    data: *mut c_void,
    size: usize,
) -> bool {
    (Interface::vtable(context).GetData)(context.as_raw(), query.as_raw(), data, size as u32, 1).0
        == 0
}

/// Publishes GPU timings of earlier captures whose queries have completed.
unsafe fn poll_gpu(capture: &mut Capture, control: &mut SharedControl) {
    for set in capture.queries.iter_mut().filter(|set| set.pending) {
        let mut disjoint = D3D11_QUERY_DATA_TIMESTAMP_DISJOINT::default();
        let mut ticks = [0u64; 4];
        let ready = query_ready(
            &capture.context,
            &set.disjoint,
            &mut disjoint as *mut _ as *mut c_void,
            std::mem::size_of::<D3D11_QUERY_DATA_TIMESTAMP_DISJOINT>(),
        ) && set.stamps.iter().zip(&mut ticks).all(|(query, value)| {
            query_ready(&capture.context, query, value as *mut u64 as *mut c_void, 8)
        });
        if !ready {
            continue;
        }
        set.pending = false;
        let to_100ns = |from: u64, to: u64| {
            (u128::from(to.saturating_sub(from)) * 10_000_000
                / u128::from(disjoint.Frequency.max(1))) as u32
        };
        let head = control.gpu_head_counter().load(Ordering::Relaxed);
        std::ptr::addr_of_mut!(control.gpu)
            .cast::<GpuSample>()
            .add(head as usize % GPU_SAMPLES)
            .write_volatile(GpuSample {
                entry: set.entry,
                acquire_wait: to_100ns(ticks[0], ticks[1]),
                copy: to_100ns(ticks[1], ticks[2]),
                release: to_100ns(ticks[2], ticks[3]),
                flags: u32::from(disjoint.Disjoint.as_bool()),
            });
        control
            .gpu_head_counter()
            .store(head.wrapping_add(1), Ordering::Release);
    }
}
unsafe fn build(
    generation: u64,
    control: &mut SharedControl,
    this: *mut c_void,
    device: ID3D11Device,
    description: &D3D11_TEXTURE2D_DESC,
) -> Result<Capture, u32> {
    // Requested configuration, so a timeout diagnosis shows what the game asked for.
    control.last_width = description.Width;
    control.last_height = description.Height;
    control.last_format = description.Format.0 as u32;
    control.last_step = 0;
    let shared_format = shareable_format(description.Format).ok_or(0xE000_0003u32)?;
    let context = device
        .GetImmediateContext()
        .map_err(|error| error.code().0 as u32)?;
    let probe = |misc: u32| -> u32 {
        let probe = D3D11_TEXTURE2D_DESC {
            Width: description.Width,
            Height: description.Height,
            MipLevels: 1,
            ArraySize: 1,
            Format: shared_format,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
            CPUAccessFlags: 0,
            MiscFlags: misc,
        };
        let mut texture = None;
        match device.CreateTexture2D(&probe, None, Some(&mut texture)) {
            Ok(()) => 0,
            Err(error) => error.code().0 as u32,
        }
    };
    control.feature_level = device.GetFeatureLevel().0 as u32;
    control.probe_plain = probe(0);
    control.probe_nt_handle = probe(D3D11_RESOURCE_MISC_SHARED_NTHANDLE.0 as u32);
    control.probe_keyed_mutex = probe(D3D11_RESOURCE_MISC_SHARED_KEYEDMUTEX.0 as u32);
    let slots = crate::create_slots(
        generation,
        control,
        &device,
        description.Width,
        description.Height,
        shared_format,
    )?;
    Ok(Capture {
        swapchain: this as usize,
        device,
        context,
        slots,
        width: description.Width,
        height: description.Height,
        source_format: description.Format,
        shared_format,
        last_capture: 0,
        timeouts: [0; 2],
        last_use: [0; 2],
        queries: Vec::new(),
        queries_tried: false,
        unreleased: None,
        held: None,
        scratch: None,
    })
}

/// SDR 8/10-bit and FP16 (scRGB) HDR, copied unchanged; the engine does any tone mapping.
/// sRGB views are copied into their UNORM family member (same typeless group).
pub(crate) fn shareable_format(format: DXGI_FORMAT) -> Option<DXGI_FORMAT> {
    match format {
        DXGI_FORMAT_B8G8R8A8_UNORM | DXGI_FORMAT_B8G8R8A8_UNORM_SRGB => {
            Some(DXGI_FORMAT_B8G8R8A8_UNORM)
        }
        DXGI_FORMAT_R8G8B8A8_UNORM | DXGI_FORMAT_R8G8B8A8_UNORM_SRGB => {
            Some(DXGI_FORMAT_R8G8B8A8_UNORM)
        }
        DXGI_FORMAT_R10G10B10A2_UNORM => Some(DXGI_FORMAT_R10G10B10A2_UNORM),
        DXGI_FORMAT_R16G16B16A16_FLOAT => Some(DXGI_FORMAT_R16G16B16A16_FLOAT),
        _ => None,
    }
}

pub fn qpc_100ns() -> i64 {
    let mut counter = 0;
    let mut frequency = 0;
    unsafe {
        let _ = windows::Win32::System::Performance::QueryPerformanceCounter(&mut counter);
        let _ = windows::Win32::System::Performance::QueryPerformanceFrequency(&mut frequency);
    }
    ((counter as i128 * 10_000_000i128) / frequency.max(1) as i128) as i64
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refused_frames_are_known_by_their_swapchain() {
        let refused = Refused([const { AtomicUsize::new(0) }; 4]);
        assert_eq!(refused.take(0x1000), None);
        refused.put(0x1000, OF_MAIN | HAS_PICTURE);
        refused.put(0x2000, 0);
        assert_eq!(refused.take(0x3000), None);
        assert_eq!(refused.take(0x1000), Some(OF_MAIN | HAS_PICTURE));
        assert_eq!(refused.take(0x1000), None);
        assert_eq!(refused.take(0x2000), Some(0));
        // More than there is room for: the newest is known.
        (1..=5).for_each(|n| refused.put(n * 0x1000, OF_MAIN));
        assert_eq!(refused.take(0x5000), Some(OF_MAIN));
    }
}
