//! Standalone OpenGL app: a test target for the GL hook (tools\gl-check.ps1). It never links the hook.
//! Usage: gl_target [seconds] [--resize] [--gdi] [--no-interop] [--second-context] [--report <file>]
//! The frame is asymmetric so an upside-down capture is detectable: top half red, bottom half blue,
//! and a yellow block in the bottom-left quarter. `--resize` changes the client size after 3 s,
//! `--gdi` swaps with gdi32 `SwapBuffers` instead of `wglSwapBuffers`, `--no-interop` makes the
//! hook behave as if the driver lacked WGL_NV_DX_interop2 (LATCH_TEST_GL_NO_INTEROP), and
//! `--second-context` deletes the GL context after 3 s and continues with a new one.
//!
//! Around every swap the app leaves unusual GL state (two different framebuffer objects bound for
//! reading and drawing, scissor test and framebuffer sRGB enabled, the default framebuffer's read
//! buffer set to GL_FRONT) and checks after the swap that nothing changed and no GL error is
//! pending; the violation count goes to the `--report` file as `frames=N state_errors=M`.

use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{GetDC, HDC};
use windows::Win32::Graphics::OpenGL::*;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{PCSTR, s, w};

// windows-rs has no binding for this opengl32 export (gdi32's SwapBuffers is bound).
#[link(name = "opengl32", kind = "raw-dylib")]
unsafe extern "system" {
    fn wglSwapBuffers(hdc: HDC) -> windows::core::BOOL;
}

const GL_READ_FRAMEBUFFER: u32 = 0x8CA8;
const GL_DRAW_FRAMEBUFFER: u32 = 0x8CA9;
const GL_READ_FRAMEBUFFER_BINDING: u32 = 0x8CAA;
const GL_DRAW_FRAMEBUFFER_BINDING: u32 = 0x8CA6;
const GL_FRAMEBUFFER_SRGB: u32 = 0x8DB9;

type GenFramebuffers = unsafe extern "system" fn(i32, *mut u32);
type BindFramebuffer = unsafe extern "system" fn(u32, u32);

fn main() {
    if let Err(error) = run() {
        eprintln!("gl target failed: {error}");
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

fn outer_size(width: i32, height: i32) -> (i32, i32) {
    let mut rect = RECT {
        left: 0,
        top: 0,
        right: width,
        bottom: height,
    };
    unsafe {
        let _ = AdjustWindowRect(&mut rect, WS_OVERLAPPEDWINDOW, false);
    }
    (rect.right - rect.left, rect.bottom - rect.top)
}

fn draw(window: HWND, frame: u64) {
    unsafe {
        let mut rect = RECT::default();
        let _ = GetClientRect(window, &mut rect);
        let (width, height) = (rect.right, rect.bottom);
        glEnable(GL_SCISSOR_TEST);
        // GL's origin is bottom-left: the lower half is y in [0, height/2).
        glScissor(0, 0, width, height / 2);
        glClearColor(0.0, 0.0, 1.0, 1.0);
        glClear(GL_COLOR_BUFFER_BIT);
        glScissor(0, 0, width / 4, height / 4);
        glClearColor(1.0, 1.0, 0.0, 1.0);
        glClear(GL_COLOR_BUFFER_BIT);
        glScissor(0, height / 2, width, height - height / 2);
        glClearColor(1.0, (frame % 120) as f32 / 400.0, 0.0, 1.0);
        glClear(GL_COLOR_BUFFER_BIT);
    }
}

fn make_context(hdc: HDC) -> Result<HGLRC, String> {
    unsafe {
        let context =
            wglCreateContext(hdc).map_err(|error| format!("wglCreateContext: {error}"))?;
        wglMakeCurrent(hdc, context).map_err(|error| format!("wglMakeCurrent: {error}"))?;
        Ok(context)
    }
}

/// State the app sets up around a swap and re-checks afterwards.
struct Probe {
    bind: BindFramebuffer,
    read_fbo: u32,
    draw_fbo: u32,
}

unsafe fn load<T>(name: PCSTR) -> Result<T, String> {
    let function = unsafe { wglGetProcAddress(name) }.ok_or("a GL 3.0 entry point is missing")?;
    Ok(unsafe { std::mem::transmute_copy(&function) })
}

impl Probe {
    unsafe fn new() -> Result<Self, String> {
        unsafe {
            let generate: GenFramebuffers = load(s!("glGenFramebuffers"))?;
            let (mut read_fbo, mut draw_fbo) = (0, 0);
            generate(1, &mut read_fbo);
            generate(1, &mut draw_fbo);
            Ok(Self {
                bind: load(s!("glBindFramebuffer"))?,
                read_fbo,
                draw_fbo,
            })
        }
    }

    unsafe fn integer(name: u32) -> i32 {
        let mut value = 0;
        unsafe { glGetIntegerv(name, &mut value) };
        value
    }

    unsafe fn before_swap(&self) {
        unsafe {
            glEnable(GL_SCISSOR_TEST);
            glEnable(GL_FRAMEBUFFER_SRGB);
            (self.bind)(GL_READ_FRAMEBUFFER, 0);
            glReadBuffer(GL_FRONT);
            (self.bind)(GL_READ_FRAMEBUFFER, self.read_fbo);
            (self.bind)(GL_DRAW_FRAMEBUFFER, self.draw_fbo);
        }
    }

    /// Number of things the swap (and the hook before it) left different.
    unsafe fn violations(&self) -> u32 {
        unsafe {
            let mut violations = 0;
            violations +=
                (Self::integer(GL_READ_FRAMEBUFFER_BINDING) != self.read_fbo as i32) as u32;
            violations +=
                (Self::integer(GL_DRAW_FRAMEBUFFER_BINDING) != self.draw_fbo as i32) as u32;
            violations += (glIsEnabled(GL_SCISSOR_TEST) == 0) as u32;
            violations += (glIsEnabled(GL_FRAMEBUFFER_SRGB) == 0) as u32;
            (self.bind)(GL_READ_FRAMEBUFFER, 0);
            violations += (Self::integer(GL_READ_BUFFER) != GL_FRONT as i32) as u32;
            (self.bind)(GL_READ_FRAMEBUFFER, self.read_fbo);
            violations += (glGetError() != 0) as u32;
            // Back to the plain default state for drawing the next frame.
            (self.bind)(GL_READ_FRAMEBUFFER, 0);
            (self.bind)(GL_DRAW_FRAMEBUFFER, 0);
            glReadBuffer(GL_BACK);
            violations
        }
    }
}

fn run() -> Result<(), String> {
    let args: Vec<String> = std::env::args().collect();
    let seconds: u64 = args
        .get(1)
        .and_then(|value| value.parse().ok())
        .unwrap_or(5);
    let flag = |name: &str| args.iter().any(|arg| arg == name);
    let report = args
        .iter()
        .position(|arg| arg == "--report")
        .and_then(|index| args.get(index + 1));
    if flag("--no-interop") {
        // Read by the hook inside this process; set before the engine injects it.
        unsafe { std::env::set_var("LATCH_TEST_GL_NO_INTEROP", "1") };
    }
    unsafe {
        let instance = GetModuleHandleW(None).map_err(|error| error.to_string())?;
        RegisterClassW(&WNDCLASSW {
            lpfnWndProc: Some(window_proc),
            hInstance: instance.into(),
            lpszClassName: w!("LatchGlTarget"),
            ..Default::default()
        });
        let (outer_width, outer_height) = outer_size(640, 360);
        let window = CreateWindowExW(
            WINDOW_EX_STYLE::default(),
            w!("LatchGlTarget"),
            w!("Latch OpenGL target"),
            WS_OVERLAPPEDWINDOW | WS_VISIBLE,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            outer_width,
            outer_height,
            None,
            None,
            Some(instance.into()),
            None,
        )
        .map_err(|error| error.to_string())?;
        let hdc = GetDC(Some(window));
        let format = PIXELFORMATDESCRIPTOR {
            nSize: size_of::<PIXELFORMATDESCRIPTOR>() as u16,
            nVersion: 1,
            dwFlags: PFD_DRAW_TO_WINDOW | PFD_SUPPORT_OPENGL | PFD_DOUBLEBUFFER,
            iPixelType: PFD_TYPE_RGBA,
            cColorBits: 32,
            cDepthBits: 24,
            iLayerType: PFD_MAIN_PLANE.0 as u8,
            ..Default::default()
        };
        let index = ChoosePixelFormat(hdc, &format);
        if index == 0 {
            return Err("ChoosePixelFormat failed".into());
        }
        SetPixelFormat(hdc, index, &format).map_err(|error| error.to_string())?;
        let mut context = make_context(hdc)?;
        let mut probe = Probe::new()?;
        let started = std::time::Instant::now();
        let (mut resized, mut recreated, mut frame, mut errors) = (false, false, 0u64, 0u32);
        let mut reported = 0;
        while started.elapsed().as_secs() < seconds {
            let mut message = MSG::default();
            while PeekMessageW(&mut message, None, 0, 0, PM_REMOVE).as_bool() {
                let _ = TranslateMessage(&message);
                DispatchMessageW(&message);
            }
            let elapsed = started.elapsed().as_secs();
            if flag("--resize") && !resized && elapsed >= 3 {
                let (width, height) = outer_size(960, 540);
                SetWindowPos(window, None, 0, 0, width, height, SWP_NOMOVE | SWP_NOZORDER)
                    .map_err(|error| error.to_string())?;
                resized = true;
            }
            if flag("--second-context") && !recreated && elapsed >= 3 {
                let _ = wglMakeCurrent(hdc, HGLRC::default());
                let _ = wglDeleteContext(context);
                context = make_context(hdc)?;
                probe = Probe::new()?;
                recreated = true;
            }
            draw(window, frame);
            probe.before_swap();
            if flag("--gdi") {
                let _ = SwapBuffers(hdc);
            } else {
                let _ = wglSwapBuffers(hdc);
            }
            errors += probe.violations();
            frame += 1;
            if let Some(path) = report
                && elapsed != reported
            {
                reported = elapsed;
                let _ = std::fs::write(
                    path,
                    format!(
                        "frames={frame} state_errors={errors} resized={resized} recreated={recreated}\n"
                    ),
                );
            }
            std::thread::sleep(std::time::Duration::from_millis(8));
        }
        if let Some(path) = report {
            let _ = std::fs::write(
                path,
                format!(
                    "frames={frame} state_errors={errors} resized={resized} recreated={recreated}\n"
                ),
            );
        }
        eprintln!(
            "gl target frames={frame} state_errors={errors} resized={resized} recreated={recreated}"
        );
    }
    Ok(())
}
