//! OpenGL capture through `WGL_NV_DX_interop2` (design after OBS Studio's
//! `plugins/win-capture/graphics-hook/gl-capture.c.h`, shared-texture path).
//!
//! `wglSwapBuffers`, `wglSwapLayerBuffers` and gdi32 `SwapBuffers` are detoured (a thread-local
//! guard stops the nested call of one into another from capturing twice). Before the real swap, on
//! the game's own GL thread with its context current, the default framebuffer's back buffer is
//! blitted (flipped vertically; GL's origin is bottom-left) into an FBO whose colour attachment is
//! a private "bridge" D3D11 texture registered with the interop extension on a D3D11 device this
//! DLL creates inside the game (on the adapter named by `GL_RENDERER` when it can be matched, else
//! the first NVIDIA adapter). The same device then runs the unchanged slot protocol:
//! `AcquireSync(FREE)`, `CopyResource(slot, bridge)`, `ReleaseSync(READY)`, `Flush`, publish. The
//! bridge exists because NVIDIA's interop refuses the NT-handle keyed-mutex slot textures (one
//! extra same-GPU copy; see `Capture::bridge`). Every GL binding or enable touched is saved and
//! restored, and nothing is read back to the CPU.
//!
//! Anything unsupported (no interop extension, GL < 3.0, multisampled default framebuffer, interop
//! open/register failure) is reported as `E_NOINTERFACE` until the first frame was published, which
//! makes the engine fall back to WGC at once instead of after its timeout.
//!
//! No import from opengl32.dll: it is resolved at run time, so loading this DLL never pulls OpenGL
//! into a Direct3D game.
#![allow(unsafe_op_in_unsafe_fn)]

use std::cell::Cell;
use std::ffi::{CStr, c_void};
use std::sync::atomic::{AtomicPtr, AtomicUsize, Ordering};
use std::sync::{Mutex, OnceLock};

use latch_shared::FramePacer;
use minhook::MinHook;
use windows::Win32::Foundation::{E_NOINTERFACE, GetLastError, HANDLE, HMODULE, HWND, RECT};
use windows::Win32::Graphics::Direct3D::{
    D3D_DRIVER_TYPE, D3D_DRIVER_TYPE_UNKNOWN, D3D_FEATURE_LEVEL, D3D_FEATURE_LEVEL_11_0,
};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BIND_SHADER_RESOURCE, D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_SDK_VERSION,
    D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT, ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC};
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory1, DXGI_ADAPTER_FLAG_SOFTWARE, IDXGIAdapter1, IDXGIFactory1,
};
use windows::Win32::Graphics::Gdi::{HDC, WindowFromDC};
use windows::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress, LoadLibraryW};
use windows::Win32::UI::WindowsAndMessaging::GetClientRect;
use windows::core::{BOOL, Interface, PCSTR, s, w};

use crate::d3d11_hook::{MAX_SLOT_TIMEOUTS, RETRY_100NS, SESSION, SharedControl, qpc_100ns};
use crate::monitor::gl::{Gl as GameGl, keeping_errors};
use crate::{FREE, ProducerSharedTexture, READY, SlotState, WAIT_TIMEOUT_CODE, acquire, release};

const GL_COLOR_BUFFER_BIT: u32 = 0x4000;
const GL_TEXTURE_2D: u32 = 0x0DE1;
const GL_TEXTURE_BINDING_2D: u32 = 0x8069;
const GL_READ_BUFFER: u32 = 0x0C02;
const GL_BACK: u32 = 0x0405;
const GL_DOUBLEBUFFER: u32 = 0x0C32;
const GL_SCISSOR_TEST: u32 = 0x0C11;
const GL_FRAMEBUFFER_SRGB: u32 = 0x8DB9;
const GL_RASTERIZER_DISCARD: u32 = 0x8C89;
const GL_NEAREST: u32 = 0x2600;
const GL_SAMPLES: u32 = 0x80A9;
const GL_RENDERER: u32 = 0x1F01;
const GL_VERSION: u32 = 0x1F02;
const GL_READ_FRAMEBUFFER: u32 = 0x8CA8;
const GL_DRAW_FRAMEBUFFER: u32 = 0x8CA9;
const GL_READ_FRAMEBUFFER_BINDING: u32 = 0x8CAA;
const GL_DRAW_FRAMEBUFFER_BINDING: u32 = 0x8CA6;
const GL_COLOR_ATTACHMENT0: u32 = 0x8CE0;
const WGL_ACCESS_WRITE_DISCARD_NV: u32 = 0x0002;

/// Build steps, recorded in `SharedControl::last_step` (the engine prints it in its diagnosis);
/// the failing HRESULT / GL error goes to `probe_plain`.
const STEP_INTEROP: u32 = 60;
const STEP_GL_VERSION: u32 = 61;
const STEP_MSAA: u32 = 62;
const STEP_D3D_DEVICE: u32 = 63;
const STEP_OPEN_DEVICE: u32 = 64;
const STEP_SLOTS: u32 = 65;
const STEP_REGISTER: u32 = 66;
const STEP_FBO: u32 = 67;
const STEP_FRAME: u32 = 68;
/// `claim_slot`'s code for a slot the consumer marked Faulted.
const SLOT_FAULTED: u32 = 0xE000_0005;

type SwapFn = unsafe extern "system" fn(HDC) -> BOOL;
type SwapLayerFn = unsafe extern "system" fn(HDC, u32) -> BOOL;
type DeleteContextFn = unsafe extern "system" fn(*mut c_void) -> BOOL;
type WglGetProcFn = unsafe extern "system" fn(*const u8) -> *mut c_void;
type WglCurrentContextFn = unsafe extern "system" fn() -> *mut c_void;
type WglCurrentDcFn = unsafe extern "system" fn() -> HDC;
type CreateDevice11Fn = unsafe extern "system" fn(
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
) -> windows::core::HRESULT;

static ORIGINAL_WGL_SWAP: AtomicPtr<c_void> = AtomicPtr::new(std::ptr::null_mut());
static ORIGINAL_GDI_SWAP: AtomicPtr<c_void> = AtomicPtr::new(std::ptr::null_mut());
static ORIGINAL_SWAP_LAYER: AtomicPtr<c_void> = AtomicPtr::new(std::ptr::null_mut());
static ORIGINAL_DELETE_CONTEXT: AtomicPtr<c_void> = AtomicPtr::new(std::ptr::null_mut());

/// The context of the capture. 0: it was deleted while another thread held `HOOK`.
static CAPTURED: AtomicUsize = AtomicUsize::new(0);

thread_local! {
    static IN_SWAP: Cell<bool> = const { Cell::new(false) };
}

/// opengl32.dll entry points that exist without a current context.
pub(crate) struct Wgl {
    module: usize,
    get_proc: WglGetProcFn,
    pub current_context: WglCurrentContextFn,
    pub current_dc: WglCurrentDcFn,
}

static WGL: OnceLock<Option<Wgl>> = OnceLock::new();

pub(crate) fn wgl() -> Option<&'static Wgl> {
    WGL.get_or_init(|| unsafe {
        let module = GetModuleHandleW(w!("opengl32.dll")).ok()?;
        let get_proc = GetProcAddress(module, s!("wglGetProcAddress"))?;
        let current_context = GetProcAddress(module, s!("wglGetCurrentContext"))?;
        let current_dc = GetProcAddress(module, s!("wglGetCurrentDC"))?;
        Some(Wgl {
            module: module.0 as usize,
            get_proc: std::mem::transmute::<_, WglGetProcFn>(get_proc),
            current_context: std::mem::transmute::<_, WglCurrentContextFn>(current_context),
            current_dc: std::mem::transmute::<_, WglCurrentDcFn>(current_dc),
        })
    })
    .as_ref()
}

/// GL 1.1 entry points come from opengl32.dll's exports, everything newer from `wglGetProcAddress`
/// (which some drivers answer with 1, 2, 3 or -1 for "unsupported").
pub(crate) unsafe fn find(wgl: &Wgl, name: &CStr, core: bool) -> Option<*mut c_void> {
    if core {
        return GetProcAddress(
            HMODULE(wgl.module as *mut c_void),
            PCSTR(name.as_ptr().cast()),
        )
        .map(|function| function as usize as *mut c_void);
    }
    let function = (wgl.get_proc)(name.as_ptr().cast());
    (!function.is_null() && !matches!(function as isize, 1..=3 | -1)).then_some(function)
}

#[derive(Clone, Copy)]
struct Gl {
    get_error: unsafe extern "system" fn() -> u32,
    get_integerv: unsafe extern "system" fn(u32, *mut i32),
    get_string: unsafe extern "system" fn(u32) -> *const u8,
    delete_textures: unsafe extern "system" fn(i32, *const u32),
    bind_texture: unsafe extern "system" fn(u32, u32),
    is_enabled: unsafe extern "system" fn(u32) -> u8,
    enable: unsafe extern "system" fn(u32),
    disable: unsafe extern "system" fn(u32),
    read_buffer: unsafe extern "system" fn(u32),
    delete_framebuffers: unsafe extern "system" fn(i32, *const u32),
    bind_framebuffer: unsafe extern "system" fn(u32, u32),
    framebuffer_texture_2d: unsafe extern "system" fn(u32, u32, u32, u32, i32),
    #[allow(clippy::type_complexity)]
    blit_framebuffer: unsafe extern "system" fn(i32, i32, i32, i32, i32, i32, i32, i32, u32, u32),
    dx_open_device: unsafe extern "system" fn(*mut c_void) -> HANDLE,
    dx_close_device: unsafe extern "system" fn(HANDLE) -> BOOL,
    dx_register: unsafe extern "system" fn(HANDLE, *mut c_void, u32, u32, u32) -> HANDLE,
    dx_unregister: unsafe extern "system" fn(HANDLE, HANDLE) -> BOOL,
    dx_lock: unsafe extern "system" fn(HANDLE, i32, *mut HANDLE) -> BOOL,
    dx_unlock: unsafe extern "system" fn(HANDLE, i32, *mut HANDLE) -> BOOL,
}

/// None when any entry point (including the whole interop extension) is missing.
unsafe fn load(wgl: &Wgl) -> Option<Gl> {
    macro_rules! entry {
        ($core:expr, $name:literal) => {
            std::mem::transmute(find(
                wgl,
                CStr::from_bytes_with_nul(concat!($name, "\0").as_bytes()).ok()?,
                $core,
            )?)
        };
    }
    Some(Gl {
        get_error: entry!(true, "glGetError"),
        get_integerv: entry!(true, "glGetIntegerv"),
        get_string: entry!(true, "glGetString"),
        delete_textures: entry!(true, "glDeleteTextures"),
        bind_texture: entry!(true, "glBindTexture"),
        is_enabled: entry!(true, "glIsEnabled"),
        enable: entry!(true, "glEnable"),
        disable: entry!(true, "glDisable"),
        read_buffer: entry!(true, "glReadBuffer"),
        delete_framebuffers: entry!(false, "glDeleteFramebuffers"),
        bind_framebuffer: entry!(false, "glBindFramebuffer"),
        framebuffer_texture_2d: entry!(false, "glFramebufferTexture2D"),
        blit_framebuffer: entry!(false, "glBlitFramebuffer"),
        dx_open_device: entry!(false, "wglDXOpenDeviceNV"),
        dx_close_device: entry!(false, "wglDXCloseDeviceNV"),
        dx_register: entry!(false, "wglDXRegisterObjectNV"),
        dx_unregister: entry!(false, "wglDXUnregisterObjectNV"),
        dx_lock: entry!(false, "wglDXLockObjectsNV"),
        dx_unlock: entry!(false, "wglDXUnlockObjectsNV"),
    })
}

unsafe fn gl_integer(gl: &Gl, name: u32) -> i32 {
    let mut value = 0;
    (gl.get_integerv)(name, &mut value);
    value
}

unsafe fn gl_string(gl: &Gl, name: u32) -> String {
    let text = (gl.get_string)(name);
    if text.is_null() {
        return String::new();
    }
    CStr::from_ptr(text.cast()).to_string_lossy().into_owned()
}

/// Everything tied to one (window, GL context, size).
struct Capture {
    hdc: usize,
    context: usize,
    width: u32,
    height: u32,
    gl: Gl,
    /// For what the monitor does in the same way.
    game: GameGl,
    #[allow(dead_code)] // Keeps the device alive for the textures and the interop registration.
    device: ID3D11Device,
    d3d_context: ID3D11DeviceContext,
    interop: HANDLE,
    /// The texture GL renders into. NVIDIA's interop refuses `SHARED_NTHANDLE` textures (measured:
    /// plain, legacy-shared and keyed-mutex-only textures register; NT-handle ones, which the
    /// engine's consumer needs, do not), so it is private and copied into the slot on the D3D side.
    bridge: Option<ID3D11Texture2D>,
    object: HANDLE,
    texture: u32,
    slots: Option<[ProducerSharedTexture; 2]>,
    fbo: u32,
    last_capture: i64,
    timeouts: [u8; 2],
}

impl Capture {
    /// Releases the registration and GL objects (only possible with the owning context current;
    /// otherwise they are leaked to the driver, which frees them with the context), then the D3D side.
    unsafe fn teardown(&mut self, context_current: bool) {
        if context_current {
            let gl = self.gl;
            if !self.object.is_invalid() {
                let _ = (gl.dx_unregister)(self.interop, self.object);
            }
            if self.texture != 0 {
                (gl.delete_textures)(1, &self.texture);
            }
            if self.fbo != 0 {
                (gl.delete_framebuffers)(1, &self.fbo);
            }
            if !self.interop.is_invalid() {
                let _ = (gl.dx_close_device)(self.interop);
            }
        }
        self.object = HANDLE::default();
        self.texture = 0;
        self.fbo = 0;
        self.interop = HANDLE::default();
        self.d3d_context.Flush();
        self.bridge = None;
        self.slots = None;
    }
}

struct DeviceCache {
    renderer: String,
    device: ID3D11Device,
    context: ID3D11DeviceContext,
}

struct GlHook {
    pacer: Option<FramePacer>,
    capture: Option<Capture>,
    device: Option<DeviceCache>,
    generation: u64,
    sequence: u64,
    retry_after: i64,
}

// Only touched under HOOK's mutex from whichever thread swaps.
unsafe impl Send for GlHook {}

impl GlHook {
    unsafe fn drop_capture(&mut self, context: *mut c_void) {
        if let Some(mut capture) = self.capture.take() {
            let current = capture.context == context as usize;
            capture.teardown(current);
        }
    }
}

static HOOK: Mutex<GlHook> = Mutex::new(GlHook {
    pacer: None,
    capture: None,
    device: None,
    generation: 0,
    sequence: 0,
    retry_after: 0,
});

/// Installs the swap detours (the caller enables all MinHook hooks at once). Best effort per
/// entry point; fails only when none could be hooked.
pub(crate) unsafe fn install() -> Result<(), String> {
    let opengl = GetModuleHandleW(w!("opengl32.dll")).map_err(|error| error.to_string())?;
    let gdi = GetModuleHandleW(w!("gdi32.dll")).map_err(|error| error.to_string())?;
    let targets = [
        (
            opengl,
            s!("wglSwapBuffers"),
            wgl_swap_buffers_detour as *mut c_void,
            &ORIGINAL_WGL_SWAP,
        ),
        (
            opengl,
            s!("wglSwapLayerBuffers"),
            wgl_swap_layer_buffers_detour as *mut c_void,
            &ORIGINAL_SWAP_LAYER,
        ),
        (
            opengl,
            s!("wglDeleteContext"),
            wgl_delete_context_detour as *mut c_void,
            &ORIGINAL_DELETE_CONTEXT,
        ),
        (
            gdi,
            s!("SwapBuffers"),
            gdi_swap_buffers_detour as *mut c_void,
            &ORIGINAL_GDI_SWAP,
        ),
    ];
    let mut hooked = 0;
    for (module, name, detour, original) in targets {
        let Some(target) = GetProcAddress(module, name) else {
            continue;
        };
        match MinHook::create_hook(target as usize as *mut c_void, detour) {
            Ok(trampoline) => {
                original.store(trampoline, Ordering::Release);
                hooked += 1;
            }
            Err(error) => eprintln!("GL hook {}: {error:?}", name.display()),
        }
    }
    if hooked == 0 {
        return Err("no OpenGL swap entry point could be hooked".into());
    }
    Ok(())
}

/// Runs the capture (once per swap call chain) and then the real swap.
unsafe fn swap(hdc: HDC, original: impl FnOnce() -> BOOL) -> BOOL {
    let nested = IN_SWAP.replace(true);
    let mut covered = false;
    if !nested {
        let (mut window, mut main) = (HWND::default(), false);
        if crate::monitor::active() || crate::wanted_ring().is_some() {
            // By window: some games take a new device context for every frame.
            window = WindowFromDC(hdc);
            main = crate::frame_presented(window.0 as u64, qpc_100ns(), || describe(window));
        }
        on_swap(hdc);
        // After the capture, which then does not contain the pictures.
        covered = crate::monitor::gl::on_swap(hdc, window, main);
    }
    let result = original();
    if covered {
        crate::monitor::gl::after_swap();
    }
    IN_SWAP.set(nested);
    result
}

unsafe fn describe(window: HWND) -> crate::Presenter {
    let mut rect = RECT::default();
    let _ = GetClientRect(window, &mut rect);
    crate::Presenter {
        api: crate::API_OPENGL,
        width: rect.right.max(0) as u32,
        height: rect.bottom.max(0) as u32,
    }
}

unsafe extern "system" fn wgl_swap_buffers_detour(hdc: HDC) -> BOOL {
    let original = ORIGINAL_WGL_SWAP.load(Ordering::Acquire);
    let original = std::mem::transmute::<*mut c_void, SwapFn>(original);
    swap(hdc, || original(hdc))
}

unsafe extern "system" fn gdi_swap_buffers_detour(hdc: HDC) -> BOOL {
    let original = ORIGINAL_GDI_SWAP.load(Ordering::Acquire);
    let original = std::mem::transmute::<*mut c_void, SwapFn>(original);
    swap(hdc, || original(hdc))
}

unsafe extern "system" fn wgl_swap_layer_buffers_detour(hdc: HDC, planes: u32) -> BOOL {
    let original = ORIGINAL_SWAP_LAYER.load(Ordering::Acquire);
    let original = std::mem::transmute::<*mut c_void, SwapLayerFn>(original);
    swap(hdc, || original(hdc, planes))
}

/// A deleted context takes its registered objects with it; drop ours before the handle value can
/// be reused by a new context (cleanly when the context is current, else leaked to the driver).
unsafe extern "system" fn wgl_delete_context_detour(context: *mut c_void) -> BOOL {
    if let Some(wgl) = wgl() {
        crate::monitor::gl::context_deleted(context, (wgl.current_context)() == context);
    }
    if let Ok(mut hook) = HOOK.try_lock() {
        if let Some(wgl) = wgl()
            && hook
                .capture
                .as_ref()
                .is_some_and(|capture| capture.context == context as usize)
        {
            hook.drop_capture((wgl.current_context)());
        }
    } else {
        let _ = CAPTURED.compare_exchange(context as usize, 0, Ordering::AcqRel, Ordering::Relaxed);
    }
    let original = ORIGINAL_DELETE_CONTEXT.load(Ordering::Acquire);
    std::mem::transmute::<*mut c_void, DeleteContextFn>(original)(context)
}

unsafe fn on_swap(hdc: HDC) {
    let Some(session) = SESSION.get() else {
        return;
    };
    let Some(wgl) = wgl() else {
        return;
    };
    // Never wait: a concurrent swap on another thread simply skips this frame.
    let Ok(mut guard) = HOOK.try_lock() else {
        return;
    };
    let hook = &mut *guard;
    if hook.capture.is_some() && CAPTURED.load(Ordering::Acquire) == 0 {
        // Its handle may already belong to a new context.
        hook.drop_capture(std::ptr::null_mut());
    }
    let control = &mut *session.control();
    let now = qpc_100ns();
    if now < hook.retry_after {
        return;
    }
    let Some(stamp) = crate::select_frame(control, &mut hook.pacer, now) else {
        return;
    };
    let context = (wgl.current_context)();
    let window = WindowFromDC(hdc);
    let mut rect = RECT::default();
    if context.is_null() || window.is_invalid() || GetClientRect(window, &mut rect).is_err() {
        return;
    }
    let (width, height) = (rect.right.max(0) as u32, rect.bottom.max(0) as u32);
    if width == 0 || height == 0 {
        return;
    }
    if let Some(capture) = &hook.capture {
        // shortcut: follow one window/context; switch only after it has been idle for 1 s
        // (context or window recreation). Pick-the-largest selection can come later.
        let same = capture.hdc == hdc.0 as usize && capture.context == context as usize;
        if !same && now - capture.last_capture < RETRY_100NS {
            return;
        }
    }
    let size = (width, height);
    if let Err((step, detail)) = frame(
        hook,
        control,
        session.event(),
        wgl,
        hdc,
        context,
        size,
        now,
        stamp,
    ) {
        if (step, detail) == (STEP_FRAME, SLOT_FAULTED) {
            // The engine attached (or hit a consumer error) and asked for a fresh generation:
            // not a producer fault, so rebuild on the next swap without backoff.
            hook.drop_capture(context);
            return;
        }
        // Until the first frame was published every failure means "this process cannot be
        // captured through OpenGL": E_NOINTERFACE gives the engine its immediate WGC fallback.
        let code = if hook.sequence == 0 {
            E_NOINTERFACE.0 as u32
        } else {
            detail
        };
        control.last_step = step;
        control.probe_plain = detail;
        session.fault(code);
        hook.drop_capture(context);
        hook.retry_after = now + RETRY_100NS;
    }
}

#[allow(clippy::too_many_arguments)]
unsafe fn frame(
    hook: &mut GlHook,
    control: &mut SharedControl,
    event: HANDLE,
    wgl: &Wgl,
    hdc: HDC,
    context: *mut c_void,
    (width, height): (u32, u32),
    now: i64,
    stamp: i64,
) -> Result<(), (u32, u32)> {
    let current = hook.capture.as_ref().is_some_and(|capture| {
        capture.hdc == hdc.0 as usize
            && capture.context == context as usize
            && capture.width == width
            && capture.height == height
    });
    if !current {
        hook.drop_capture(context);
        // Continue after whatever generation a D3D producer in this process published.
        let existing = control
            .slots
            .iter()
            .map(|slot| slot.generation_atomic().load(Ordering::Acquire))
            .max()
            .unwrap_or(0);
        hook.generation = hook.generation.max(existing) + 1;
        let game = GameGl::load(wgl).ok_or((STEP_INTEROP, 0))?;
        let built = keeping_errors(&game, || {
            build(hook, control, wgl, game, hdc, context, width, height)
        });
        hook.capture = Some(built?);
        CAPTURED.store(context as usize, Ordering::Release);
    }
    let capture = hook.capture.as_mut().expect("GL capture was built");
    capture.last_capture = now;
    let Some(index) = crate::claim_slot(control).map_err(|code| (STEP_FRAME, code))? else {
        return Ok(());
    };
    let slots = capture.slots.as_ref().expect("slots exist while capturing");
    let mutex = &slots[index].mutex;
    match acquire(mutex, FREE, 0) {
        0 => capture.timeouts[index] = 0,
        WAIT_TIMEOUT_CODE => {
            // Not owned: never ReleaseSync. Bounded: repeated timeouts fault the generation.
            control.slots[index].set_state(SlotState::Free);
            control.dropped_counter().fetch_add(1, Ordering::Relaxed);
            capture.timeouts[index] += 1;
            return if capture.timeouts[index] >= MAX_SLOT_TIMEOUTS {
                Err((STEP_FRAME, WAIT_TIMEOUT_CODE))
            } else {
                Ok(())
            };
        }
        code => return Err((STEP_FRAME, code)),
    }
    // GL renders into the bridge texture (interop-locked), then the D3D side copies it into the
    // slot this thread owns through the keyed mutex.
    let game = capture.game;
    keeping_errors(&game, || blit(capture))?;
    let slots = capture.slots.as_ref().expect("slots exist while capturing");
    let bridge = capture
        .bridge
        .as_ref()
        .expect("bridge exists while capturing");
    capture
        .d3d_context
        .CopyResource(&slots[index].texture, bridge);
    let released = release(&slots[index].mutex, READY);
    if released != 0 {
        return Err((STEP_FRAME, released));
    }
    capture.d3d_context.Flush();
    crate::publish_slot(control, event, index, &mut hook.sequence, stamp);
    Ok(())
}

/// Back buffer -> bridge texture (flipped), with every touched piece of GL state put back.
unsafe fn blit(capture: &mut Capture) -> Result<(), (u32, u32)> {
    let gl = capture.gl;
    let mut object = capture.object;
    if (gl.dx_lock)(capture.interop, 1, &mut object).0 == 0 {
        return Err((STEP_FRAME, 0xE000_0021));
    }
    let saved_draw = gl_integer(&gl, GL_DRAW_FRAMEBUFFER_BINDING) as u32;
    let saved_read = gl_integer(&gl, GL_READ_FRAMEBUFFER_BINDING) as u32;
    let (game, viewports) = (capture.game, capture.game.has_viewports());
    let scissor = game.is_on(GL_SCISSOR_TEST, viewports);
    let srgb = (gl.is_enabled)(GL_FRAMEBUFFER_SRGB) != 0;
    // NVIDIA can drop blits while it is on.
    let discard = (gl.is_enabled)(GL_RASTERIZER_DISCARD) != 0;
    if scissor {
        game.switch(GL_SCISSOR_TEST, false, viewports);
    }
    if srgb {
        (gl.disable)(GL_FRAMEBUFFER_SRGB);
    }
    if discard {
        (gl.disable)(GL_RASTERIZER_DISCARD);
    }
    // The read-buffer selection belongs to the framebuffer object (here the default one).
    (gl.bind_framebuffer)(GL_READ_FRAMEBUFFER, 0);
    let saved_read_buffer = gl_integer(&gl, GL_READ_BUFFER) as u32;
    if saved_read_buffer != GL_BACK {
        (gl.read_buffer)(GL_BACK);
    }
    (gl.bind_framebuffer)(GL_DRAW_FRAMEBUFFER, capture.fbo);
    (gl.framebuffer_texture_2d)(
        GL_DRAW_FRAMEBUFFER,
        GL_COLOR_ATTACHMENT0,
        GL_TEXTURE_2D,
        capture.texture,
        0,
    );
    let (width, height) = (capture.width as i32, capture.height as i32);
    (gl.blit_framebuffer)(
        0,
        0,
        width,
        height, // source: the back buffer
        0,
        height,
        width,
        0, // destination, Y reversed: GL rows run bottom-up
        GL_COLOR_BUFFER_BIT,
        GL_NEAREST,
    );
    let error = (gl.get_error)();
    if saved_read_buffer != GL_BACK {
        (gl.read_buffer)(saved_read_buffer);
    }
    (gl.bind_framebuffer)(GL_READ_FRAMEBUFFER, saved_read);
    (gl.bind_framebuffer)(GL_DRAW_FRAMEBUFFER, saved_draw);
    if scissor {
        game.switch(GL_SCISSOR_TEST, true, viewports);
    }
    if srgb {
        (gl.enable)(GL_FRAMEBUFFER_SRGB);
    }
    if discard {
        (gl.enable)(GL_RASTERIZER_DISCARD);
    }
    let unlocked = (gl.dx_unlock)(capture.interop, 1, &mut object).0 != 0;
    if error != 0 {
        return Err((STEP_FRAME, error));
    }
    if !unlocked {
        return Err((STEP_FRAME, 0xE000_0022));
    }
    Ok(())
}

/// All failures return (step, detail); the capture so far is torn down here.
#[allow(clippy::too_many_arguments)]
unsafe fn build(
    hook: &mut GlHook,
    control: &mut SharedControl,
    wgl: &Wgl,
    game: GameGl,
    hdc: HDC,
    context: *mut c_void,
    width: u32,
    height: u32,
) -> Result<Capture, (u32, u32)> {
    control.last_width = width;
    control.last_height = height;
    control.last_format = DXGI_FORMAT_B8G8R8A8_UNORM.0 as u32;
    // Test override: behave as if the driver lacks the interop extension.
    if std::env::var_os("LATCH_TEST_GL_NO_INTEROP").is_some() {
        return Err((STEP_INTEROP, 0));
    }
    let gl = load(wgl).ok_or((STEP_INTEROP, 0))?;
    let major = gl_string(&gl, GL_VERSION)
        .split('.')
        .next()
        .and_then(|major| major.trim().parse::<u32>().ok())
        .unwrap_or(0);
    if major < 3 {
        // shortcut: GL 2.1 contexts with ARB/EXT framebuffer blit are not supported.
        return Err((STEP_GL_VERSION, major));
    }
    // A multisampled default framebuffer cannot be resolved and flipped in one blit.
    // shortcut: it would need a resolve into an intermediate texture first; such games use WGC.
    let saved_draw = gl_integer(&gl, GL_DRAW_FRAMEBUFFER_BINDING) as u32;
    (gl.bind_framebuffer)(GL_DRAW_FRAMEBUFFER, 0);
    let samples = gl_integer(&gl, GL_SAMPLES);
    let double = gl_integer(&gl, GL_DOUBLEBUFFER) != 0;
    (gl.bind_framebuffer)(GL_DRAW_FRAMEBUFFER, saved_draw);
    // Without a back buffer, reading it is an error, which a context without errors must not get.
    if !double {
        return Err((STEP_FRAME, 0));
    }
    if samples > 0 {
        return Err((STEP_MSAA, samples as u32));
    }
    let renderer = gl_string(&gl, GL_RENDERER);
    let (device, d3d_context) =
        device_for(hook, &renderer).map_err(|code| (STEP_D3D_DEVICE, code))?;
    control.feature_level = device.GetFeatureLevel().0 as u32;
    let mut capture = Capture {
        hdc: hdc.0 as usize,
        context: context as usize,
        width,
        height,
        gl,
        game,
        device,
        d3d_context,
        interop: HANDLE::default(),
        bridge: None,
        object: HANDLE::default(),
        texture: 0,
        slots: None,
        fbo: 0,
        last_capture: 0,
        timeouts: [0; 2],
    };
    match fill(&mut capture, hook.generation, control) {
        Ok(()) => Ok(capture),
        Err(failure) => {
            capture.teardown(true);
            Err(failure)
        }
    }
}

unsafe fn fill(
    capture: &mut Capture,
    generation: u64,
    control: &mut SharedControl,
) -> Result<(), (u32, u32)> {
    let gl = capture.gl;
    capture.interop = (gl.dx_open_device)(capture.device.as_raw());
    if capture.interop.is_invalid() {
        return Err((STEP_OPEN_DEVICE, GetLastError().0));
    }
    capture.slots = Some(
        crate::create_slots(
            generation,
            control,
            &capture.device,
            capture.width,
            capture.height,
            DXGI_FORMAT_B8G8R8A8_UNORM,
        )
        .map_err(|code| (STEP_SLOTS, code))?,
    );
    let description = D3D11_TEXTURE2D_DESC {
        Width: capture.width,
        Height: capture.height,
        MipLevels: 1,
        ArraySize: 1,
        Format: DXGI_FORMAT_B8G8R8A8_UNORM,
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
        .CreateTexture2D(&description, None, Some(&mut capture.bridge))
        .map_err(|error| (STEP_SLOTS, error.code().0 as u32))?;
    let bridge = capture.bridge.as_ref().ok_or((STEP_SLOTS, 0))?;
    let saved_texture = gl_integer(&gl, GL_TEXTURE_BINDING_2D) as u32;
    capture.texture = capture.game.new_texture();
    capture.object = (gl.dx_register)(
        capture.interop,
        bridge.as_raw(),
        capture.texture,
        GL_TEXTURE_2D,
        WGL_ACCESS_WRITE_DISCARD_NV,
    );
    (gl.bind_texture)(GL_TEXTURE_2D, saved_texture);
    if capture.object.is_invalid() {
        return Err((STEP_REGISTER, GetLastError().0));
    }
    let saved_draw = gl_integer(&gl, GL_DRAW_FRAMEBUFFER_BINDING) as u32;
    capture.fbo = capture.game.new_framebuffer();
    (gl.bind_framebuffer)(GL_DRAW_FRAMEBUFFER, saved_draw);
    let error = (gl.get_error)();
    if capture.fbo == 0 || error != 0 {
        return Err((STEP_FBO, error));
    }
    Ok(())
}

/// The process-wide D3D11 device for this GL renderer (created once, kept for the process).
unsafe fn device_for(
    hook: &mut GlHook,
    renderer: &str,
) -> Result<(ID3D11Device, ID3D11DeviceContext), u32> {
    if let Some(cache) = hook
        .device
        .as_ref()
        .filter(|cache| cache.renderer == renderer)
    {
        return Ok((cache.device.clone(), cache.context.clone()));
    }
    let adapter = pick_adapter(renderer).ok_or(E_NOINTERFACE.0 as u32)?;
    let d3d11 = LoadLibraryW(w!("d3d11.dll")).map_err(|error| error.code().0 as u32)?;
    let create = GetProcAddress(d3d11, s!("D3D11CreateDevice")).ok_or(E_NOINTERFACE.0 as u32)?;
    let create = std::mem::transmute::<_, CreateDevice11Fn>(create);
    let (mut device, mut context) = (None, None);
    create(
        adapter.as_raw(),
        D3D_DRIVER_TYPE_UNKNOWN,
        HMODULE::default(),
        D3D11_CREATE_DEVICE_BGRA_SUPPORT.0 as u32,
        [D3D_FEATURE_LEVEL_11_0].as_ptr(),
        1,
        D3D11_SDK_VERSION,
        &mut device,
        std::ptr::null_mut(),
        &mut context,
    )
    .ok()
    .map_err(|error| error.code().0 as u32)?;
    let device = device.ok_or(E_NOINTERFACE.0 as u32)?;
    let context = context.ok_or(E_NOINTERFACE.0 as u32)?;
    hook.device = Some(DeviceCache {
        renderer: renderer.to_owned(),
        device: device.clone(),
        context: context.clone(),
    });
    Ok((device, context))
}

/// The adapter whose DXGI name appears in `GL_RENDERER`, else the first adapter of the vendor the
/// renderer names, else the first NVIDIA adapter (Latch's capture device), else adapter 0.
unsafe fn pick_adapter(renderer: &str) -> Option<IDXGIAdapter1> {
    let factory: IDXGIFactory1 = CreateDXGIFactory1().ok()?;
    let renderer = renderer.to_ascii_lowercase();
    let vendor = if renderer.contains("nvidia") || renderer.contains("geforce") {
        Some(0x10DE)
    } else if renderer.contains("amd") || renderer.contains("radeon") || renderer.contains("ati ") {
        Some(0x1002)
    } else if renderer.contains("intel") {
        Some(0x8086)
    } else {
        None
    };
    let (mut by_vendor, mut nvidia, mut first) = (None, None, None);
    for index in 0.. {
        let Ok(adapter) = factory.EnumAdapters1(index) else {
            break;
        };
        let Ok(description) = adapter.GetDesc1() else {
            continue;
        };
        if description.Flags & DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32 != 0 {
            continue;
        }
        let name = String::from_utf16_lossy(&description.Description)
            .trim_end_matches('\0')
            .to_ascii_lowercase();
        if !name.is_empty() && renderer.contains(&name) {
            return Some(adapter);
        }
        if Some(description.VendorId) == vendor && by_vendor.is_none() {
            by_vendor = Some(adapter.clone());
        }
        if description.VendorId == 0x10DE && nvidia.is_none() {
            nvidia = Some(adapter.clone());
        }
        first.get_or_insert(adapter);
    }
    by_vendor.or(nvidia).or(first)
}
