//! Standalone OpenGL app: a test target for the GL hook (tools\gl-check.ps1). It never links the hook.
//! Usage: gl_target [seconds] [--resize] [--gdi] [--no-interop] [--second-context] [--report <file>]
//!        [--gl core|compat|2.1] [--samples <n>] [--srgb] [--awkward] [--feedback] [--plain] [--shot <file>]
//!        [--no-error] [--own-names] [--still] [--subroutines]
//! The frame is asymmetric so an upside-down capture is detectable: top half red, bottom half blue,
//! and a yellow block in the bottom-left quarter. `--resize` changes the client size after 3 s,
//! `--gdi` swaps with gdi32 `SwapBuffers` instead of `wglSwapBuffers`, `--no-interop` makes the
//! hook behave as if the driver lacked WGL_NV_DX_interop2 (LATCH_TEST_GL_NO_INTEROP), and
//! `--second-context` deletes the GL context after 3 s and continues with a new one.
//!
//! `--gl` asks for a 4.6 core, 4.6 compatibility or 2.1 context, `--samples` and `--srgb` for such a
//! back buffer; with 2.1 the hook also draws as in a context of that age (LATCH_TEST_GL_LEGACY).
//! `--awkward` presents from changing threads, swaps without a current context now and
//! then, and has a second window with a context of its own. `--feedback` swaps while transform
//! feedback runs. `--shot` writes what is on screen once a second as PPM (the second window to
//! `<file>.second`).
//!
//! `--no-error` makes contexts without error checks (use with `--plain`). `--own-names` uses textures and
//! framebuffers by names counted up from 1 that it never asked the driver for, and counts those that
//! somebody else has (with `--plain`). `--still` has a back buffer that keeps its content and redraws
//! only every 30th frame. `--subroutines` swaps with a program that has subroutine uniforms.
//!
//! Around every swap the app leaves the context in a state that hides or spoils anything drawn
//! carelessly, with an error pending, and checks after the swap that state and errors are the same
//! (`--plain`: neither). The number of differences goes to the `--report` file as
//! `frames=N state_errors=M`, with the first of them.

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
const GL_FRAMEBUFFER_SRGB: u32 = 0x8DB9;
const GL_RASTERIZER_DISCARD: u32 = 0x8C89;
const GL_TEXTURE0: u32 = 0x84C0;
const GL_PIXEL_UNPACK_BUFFER: u32 = 0x88EC;
const GL_TRANSFORM_FEEDBACK_BUFFER: u32 = 0x8C8E;

macro_rules! functions {
    ($($field:ident = $name:literal ($($arg:ty),*) $(-> $ret:ty)?;)*) => {
        /// What came after OpenGL 1.1; `None` where the context does not have it.
        #[derive(Clone, Copy)]
        struct Gl { $($field: Option<unsafe extern "system" fn($($arg),*) $(-> $ret)?>,)* }

        impl Gl {
            unsafe fn load() -> Self {
                unsafe { Self { $($field: load(PCSTR($name.as_ptr().cast())),)* } }
            }
        }
    };
}

functions! {
    gen_framebuffers = c"glGenFramebuffers"(i32, *mut u32);
    bind_framebuffer = c"glBindFramebuffer"(u32, u32);
    gen_vertex_arrays = c"glGenVertexArrays"(i32, *mut u32);
    bind_vertex_array = c"glBindVertexArray"(u32);
    gen_buffers = c"glGenBuffers"(i32, *mut u32);
    bind_buffer = c"glBindBuffer"(u32, u32);
    bind_buffer_base = c"glBindBufferBase"(u32, u32, u32);
    buffer_data = c"glBufferData"(u32, isize, *const u8, u32);
    active_texture = c"glActiveTexture"(u32);
    gen_samplers = c"glGenSamplers"(i32, *mut u32);
    bind_sampler = c"glBindSampler"(u32, u32);
    create_shader = c"glCreateShader"(u32) -> u32;
    shader_source = c"glShaderSource"(u32, i32, *const PCSTR, *const i32);
    compile_shader = c"glCompileShader"(u32);
    create_program = c"glCreateProgram"() -> u32;
    attach_shader = c"glAttachShader"(u32, u32);
    feedback_varyings = c"glTransformFeedbackVaryings"(u32, i32, *const PCSTR, u32);
    link_program = c"glLinkProgram"(u32);
    use_program = c"glUseProgram"(u32);
    set_subroutines = c"glUniformSubroutinesuiv"(u32, i32, *const u32);
    get_subroutine = c"glGetUniformSubroutineuiv"(u32, i32, *mut u32);
    bind_framebuffer_ext = c"glBindFramebufferEXT"(u32, u32);
    delete_framebuffers = c"glDeleteFramebuffers"(i32, *const u32);
    is_framebuffer = c"glIsFramebuffer"(u32) -> u8;
    delete_program = c"glDeleteProgram"(u32);
    is_program = c"glIsProgram"(u32) -> u8;
    begin_feedback = c"glBeginTransformFeedback"(u32);
    end_feedback = c"glEndTransformFeedback"();
    begin_query = c"glBeginQuery"(u32, u32);
    blend_func_separate = c"glBlendFuncSeparate"(u32, u32, u32, u32);
    blend_equation_separate = c"glBlendEquationSeparate"(u32, u32);
    blend_equation = c"glBlendEquation"(u32);
    blend_func_indexed = c"glBlendFunci"(u32, u32, u32);
    viewport_indexed = c"glViewportIndexedf"(u32, f32, f32, f32, f32);
    sample_coverage = c"glSampleCoverage"(f32, u8);
    sample_mask = c"glSampleMaski"(u32, u32);
    clip_control = c"glClipControl"(u32, u32);
    is_enabled_indexed = c"glIsEnabledi"(u32, u32) -> u8;
    enable_indexed = c"glEnablei"(u32, u32);
    disable_indexed = c"glDisablei"(u32, u32);
    get_indexed = c"glGetIntegeri_v"(u32, u32, *mut i32);
    get_floats_indexed = c"glGetFloati_v"(u32, u32, *mut f32);
}

/// Switches turned on around the swap. The context knows only some of them.
const SWITCHES: [u32; 19] = [
    GL_SCISSOR_TEST,
    GL_DEPTH_TEST,
    GL_STENCIL_TEST,
    GL_CULL_FACE,
    GL_COLOR_LOGIC_OP,
    GL_POLYGON_SMOOTH,
    GL_POLYGON_STIPPLE,
    GL_ALPHA_TEST,
    GL_CLIP_PLANE0,
    GL_CLIP_PLANE5,
    GL_FRAMEBUFFER_SRGB,
    GL_RASTERIZER_DISCARD,
    0x809E, // SAMPLE_ALPHA_TO_COVERAGE
    0x809F, // SAMPLE_ALPHA_TO_ONE
    0x80A0, // SAMPLE_COVERAGE
    0x8E51, // SAMPLE_MASK
    0x8F9D, // PRIMITIVE_RESTART
    0x8890, // DEPTH_BOUNDS_TEST_EXT
    0x9346, // CONSERVATIVE_RASTERIZATION_NV
];

/// Everything else that is compared.
const VALUES: [u32; 90] = [
    0x0B00, 0x0B40, 0x0B45, 0x0B46, 0x0B70, 0x0B72, 0x0B74, 0x0B92, 0x0B93, 0x0B94, 0x0B95, 0x0B96,
    0x0B97, 0x0B98, 0x0BA0, 0x0BA2, 0x0BA6, 0x0BA7, 0x0BC1, 0x0BC2, 0x0BD0, 0x0BE2, 0x0BF0, 0x0C01,
    0x0C02, 0x0C10, 0x0C22, 0x0C23, 0x0CF0, 0x0CF1, 0x0CF2, 0x0CF3, 0x0CF4, 0x0CF5, 0x0D00, 0x0D02,
    0x0D03, 0x0D04, 0x0D05, 0x0D10, 0x0D11, 0x0D14, 0x0D15, 0x0D16, 0x0D17, 0x0D18, 0x0D19, 0x0D1A,
    0x0D1B, 0x0D1C, 0x0D1D, 0x0BB0, 0x0BB1, 0x8005, 0x8009, 0x8069, 0x806D, 0x806E, 0x80AA, 0x80AB,
    0x80C8, 0x80C9, 0x80CA, 0x80CB, 0x825A, 0x84E0, 0x84E1, 0x85B5, 0x883D, 0x8894, 0x8895, 0x88ED,
    0x88EF, 0x8919, 0x8A28, 0x8B8D, 0x8C8F, 0x8CA6, 0x8CA7, 0x8CAA, 0x8E23, 0x8E24, 0x8E25, 0x8E72,
    0x8F36, 0x8F37, 0x8F9E, 0x90D2, 0x935C, 0x935D,
];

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

type ChooseFormat =
    unsafe extern "system" fn(HDC, *const i32, *const f32, u32, *mut i32, *mut u32) -> i32;
type CreateContext = unsafe extern "system" fn(HDC, HGLRC, *const i32) -> HGLRC;

/// Entry points belong to a context, so this needs a current one.
unsafe fn load<T>(name: PCSTR) -> Option<T> {
    let function = unsafe { wglGetProcAddress(name) }?;
    Some(unsafe { std::mem::transmute_copy(&function) })
}

/// The kind of context asked for with `--gl`.
#[derive(Clone, Copy)]
struct Kind {
    /// Attributes for `wglCreateContextAttribsARB`; `None`: a plain context.
    attributes: Option<[i32; 7]>,
    no_error: bool,
}

impl Kind {
    fn new(name: Option<&str>, no_error: bool) -> Result<Self, String> {
        // Major and minor version, profile.
        let attributes = |major, minor, profile| [0x2091, major, 0x2092, minor, 0x9126, profile, 0];
        let attributes = match name {
            None => None,
            Some("core") => Some(attributes(4, 6, 1)),
            Some("compat") => Some(attributes(4, 6, 2)),
            Some("2.1") => Some([0x2091, 2, 0x2092, 1, 0, 0, 0]),
            Some(other) => return Err(format!("unknown context {other}")),
        };
        Ok(Self {
            attributes,
            no_error,
        })
    }

    fn context(self, hdc: HDC) -> Result<HGLRC, String> {
        unsafe {
            let plain =
                wglCreateContext(hdc).map_err(|error| format!("wglCreateContext: {error}"))?;
            wglMakeCurrent(hdc, plain).map_err(|error| format!("wglMakeCurrent: {error}"))?;
            let Some(attributes) = self.attributes else {
                return Ok(plain);
            };
            let create: CreateContext =
                load(s!("wglCreateContextAttribsARB")).ok_or("no wglCreateContextAttribsARB")?;
            let mut attributes = attributes.to_vec();
            if self.no_error {
                // Before the end: WGL_CONTEXT_OPENGL_NO_ERROR_ARB.
                attributes.splice(4..4, [0x31B3, 1]);
            }
            let context = create(hdc, HGLRC::default(), attributes.as_ptr());
            if context.is_invalid() {
                return Err("wglCreateContextAttribsARB failed".into());
            }
            wglMakeCurrent(hdc, context).map_err(|error| format!("wglMakeCurrent: {error}"))?;
            let _ = wglDeleteContext(plain);
            Ok(context)
        }
    }
}

/// A window with a pixel format. Multisampling, sRGB and a back buffer that keeps its content can only
/// be asked for with an extension, which takes another window with a context.
fn make_window(
    size: (i32, i32),
    samples: i32,
    srgb: bool,
    still: bool,
) -> Result<(HWND, HDC), String> {
    unsafe {
        let instance = GetModuleHandleW(None).map_err(|error| error.to_string())?;
        let (outer_width, outer_height) = outer_size(size.0, size.1);
        let window = |style| {
            CreateWindowExW(
                WINDOW_EX_STYLE::default(),
                w!("LatchGlTarget"),
                w!("Latch OpenGL target"),
                WS_OVERLAPPEDWINDOW | style,
                CW_USEDEFAULT,
                CW_USEDEFAULT,
                outer_width,
                outer_height,
                None,
                None,
                Some(instance.into()),
                None,
            )
            .map_err(|error| error.to_string())
        };
        let format = PIXELFORMATDESCRIPTOR {
            nSize: size_of::<PIXELFORMATDESCRIPTOR>() as u16,
            nVersion: 1,
            dwFlags: PFD_DRAW_TO_WINDOW | PFD_SUPPORT_OPENGL | PFD_DOUBLEBUFFER,
            iPixelType: PFD_TYPE_RGBA,
            cColorBits: 32,
            cDepthBits: 24,
            cStencilBits: 8,
            iLayerType: PFD_MAIN_PLANE.0 as u8,
            ..Default::default()
        };
        let prepare = |hdc, index| {
            if index == 0 {
                return Err("no pixel format".to_string());
            }
            SetPixelFormat(hdc, index, &format).map_err(|error| error.to_string())
        };
        let mut index = 0;
        if samples > 0 || srgb || still {
            let helper = window(WINDOW_STYLE::default())?;
            let hdc = GetDC(Some(helper));
            prepare(hdc, ChoosePixelFormat(hdc, &format))?;
            let context = Kind::new(None, false)?.context(hdc)?;
            let choose: ChooseFormat =
                load(s!("wglChoosePixelFormatARB")).ok_or("no wglChoosePixelFormatARB")?;
            // Window, OpenGL, double buffer, colour, depth and stencil bits, samples, sRGB.
            let mut wanted = vec![0x2001, 1, 0x2010, 1, 0x2011, 1, 0x2014, 24, 0x2022, 24];
            wanted.extend([0x2023, 8]);
            if samples > 0 {
                wanted.extend([0x2041, 1, 0x2042, samples]);
            }
            if srgb {
                wanted.extend([0x20A9, 1]);
            }
            if still {
                wanted.extend([0x2007, 0x2029]);
            }
            wanted.push(0);
            let mut count = 0;
            choose(
                hdc,
                wanted.as_ptr(),
                std::ptr::null(),
                1,
                &mut index,
                &mut count,
            );
            let _ = wglMakeCurrent(HDC::default(), HGLRC::default());
            let _ = wglDeleteContext(context);
            let _ = DestroyWindow(helper);
            if count == 0 {
                return Err("no such pixel format".into());
            }
        }
        let window = window(WS_VISIBLE)?;
        let hdc = GetDC(Some(window));
        if index == 0 {
            index = ChoosePixelFormat(hdc, &format);
        }
        prepare(hdc, index)?;
        Ok((window, hdc))
    }
}

/// State the app sets up around a swap and compares afterwards.
struct Probe {
    gl: Gl,
    read_fbo: u32,
    draw_fbo: u32,
    vertex_array: u32,
    buffer: u32,
    texture: u32,
    sampler: u32,
    program: u32,
    /// Those that this context has.
    switches: Vec<u32>,
    values: Vec<u32>,
    feedback: bool,
    subroutines: bool,
    /// The program does not link any more.
    broken: bool,
}

impl Probe {
    unsafe fn new(feedback: bool, subroutines: bool) -> Self {
        unsafe {
            let gl = Gl::load();
            let make = |generate: Option<unsafe extern "system" fn(i32, *mut u32)>| {
                let mut name = 0;
                if let Some(generate) = generate {
                    generate(1, &mut name);
                }
                name
            };
            let mut texture = 0;
            glGenTextures(1, &mut texture);
            while glGetError() != 0 {}
            let known = |ask: &dyn Fn()| {
                ask();
                glGetError() == 0
            };
            let switches = SWITCHES.into_iter().filter(|name| {
                known(&|| {
                    glIsEnabled(*name);
                })
            });
            let values = VALUES.into_iter().filter(|name| {
                known(&|| {
                    Self::value(*name);
                })
            });
            let mut probe = Self {
                switches: switches.collect(),
                values: values.collect(),
                read_fbo: make(gl.gen_framebuffers),
                draw_fbo: make(gl.gen_framebuffers),
                vertex_array: make(gl.gen_vertex_arrays),
                buffer: make(gl.gen_buffers),
                sampler: make(gl.gen_samplers),
                program: 0,
                texture,
                feedback,
                subroutines,
                broken: false,
                gl,
            };
            if let (Some(bind), Some(data)) = (gl.bind_buffer, gl.buffer_data) {
                bind(GL_PIXEL_UNPACK_BUFFER, probe.buffer);
                data(GL_PIXEL_UNPACK_BUFFER, 4096, std::ptr::null(), 0x88E4);
                bind(GL_PIXEL_UNPACK_BUFFER, 0);
            }
            probe.make_program();
            probe
        }
    }

    unsafe fn make_program(&mut self) {
        unsafe {
            let gl = &self.gl;
            let (Some(shader), Some(source), Some(compile)) =
                (gl.create_shader, gl.shader_source, gl.compile_shader)
            else {
                return;
            };
            let (Some(create), Some(attach), Some(link)) =
                (gl.create_program, gl.attach_shader, gl.link_program)
            else {
                return;
            };
            self.program = create();
            self.broken = false;
            let vertex = if self.subroutines {
                s!("#version 400
                    subroutine vec4 Place();
                    subroutine(Place) vec4 first() { return vec4(0.0); }
                    subroutine(Place) vec4 second() { return vec4(1.0); }
                    subroutine uniform Place place;
                    void main() { gl_Position = place(); }")
            } else {
                s!("#version 120\nvoid main() { gl_Position = vec4(0.0); }")
            };
            for (kind, text) in [
                (0x8B31, vertex),
                (
                    0x8B30,
                    s!("#version 120\nvoid main() { gl_FragColor = vec4(0.0); }"),
                ),
            ] {
                let shader = shader(kind);
                source(shader, 1, &text, std::ptr::null());
                compile(shader);
                attach(self.program, shader);
            }
            if let Some(varyings) = gl.feedback_varyings {
                varyings(self.program, 1, &s!("gl_Position"), 0x8C8C);
            }
            link(self.program);
        }
    }

    unsafe fn value(name: u32) -> [f64; 16] {
        let mut value = [0.0; 16];
        unsafe { glGetDoublev(name, value.as_mut_ptr()) };
        value
    }

    unsafe fn bind_framebuffers(&self, read: u32, draw: u32) {
        if let Some(bind) = self.gl.bind_framebuffer {
            unsafe {
                bind(GL_READ_FRAMEBUFFER, read);
                bind(GL_DRAW_FRAMEBUFFER, draw);
            }
        }
    }

    unsafe fn snapshot(&self) -> Vec<(String, Vec<f64>)> {
        unsafe {
            let gl = &self.gl;
            let mut all = Vec::new();
            for name in &self.switches {
                all.push((
                    format!("switch {name:x}"),
                    vec![f64::from(glIsEnabled(*name))],
                ));
            }
            for name in &self.values {
                all.push((format!("value {name:x}"), Self::value(*name).to_vec()));
            }
            if let (Some(enabled), Some(get)) = (gl.is_enabled_indexed, gl.get_indexed)
                && gl.blend_func_indexed.is_some()
            {
                for index in 0..8 {
                    let on = f64::from(enabled(GL_BLEND, index));
                    all.push((format!("blend {index}"), vec![on]));
                    for name in [0x80C8, 0x80C9, 0x80CA, 0x80CB, 0x8009, 0x883D, 0x0C23] {
                        let mut value = [0; 4];
                        get(name, index, value.as_mut_ptr());
                        let value = value.map(f64::from).to_vec();
                        all.push((format!("value {name:x} of buffer {index}"), value));
                    }
                }
            }
            if let (Some(enabled), Some(get)) = (gl.is_enabled_indexed, gl.get_floats_indexed) {
                for index in 0..16 {
                    let mut value = [0.0; 4];
                    get(GL_VIEWPORT, index, value.as_mut_ptr());
                    let mut value = value.map(f64::from).to_vec();
                    value.push(f64::from(enabled(GL_SCISSOR_TEST, index)));
                    all.push((format!("viewport {index}"), value));
                }
            }
            if self.subroutines
                && let Some(get) = gl.get_subroutine
            {
                let mut index = 0;
                get(0x8B31, 0, &mut index);
                all.push(("subroutine".into(), vec![f64::from(index)]));
            }
            // Not while transform feedback runs: it forbids none of this, but keeps the program.
            if let Some(active) = gl.active_texture {
                let unit = Self::value(0x84E0)[0] as u32;
                for index in 0..8 {
                    active(GL_TEXTURE0 + index);
                    let bound = [GL_TEXTURE_BINDING_2D, 0x8919].map(|name| Self::value(name)[0]);
                    all.push((format!("texture unit {index}"), bound.to_vec()));
                }
                active(unit);
            }
            if gl.bind_framebuffer.is_some() {
                let bound = [0x8CAA, 0x8CA6].map(|name| Self::value(name)[0] as u32);
                self.bind_framebuffers(0, 0);
                let buffers = [GL_READ_BUFFER, GL_DRAW_BUFFER].map(|name| Self::value(name)[0]);
                all.push(("buffers of the window".into(), buffers.to_vec()));
                self.bind_framebuffers(bound[0], bound[1]);
            }
            // Names that this context does not have.
            while glGetError() != 0 {}
            all
        }
    }

    unsafe fn before_swap(&mut self, frame: u64) -> (Vec<(String, Vec<f64>)>, u32) {
        unsafe {
            let gl = self.gl;
            self.bind_framebuffers(0, 0);
            glReadBuffer(GL_FRONT);
            // Not in turn with several samples: then what the hook drew in one frame can stay in the
            // next ones (measured with NVIDIA; either value alone is fine).
            let front = frame.is_multiple_of(2) && Self::value(0x80A9)[0] == 0.0;
            glDrawBuffer(if front { GL_FRONT } else { GL_NONE });
            self.bind_framebuffers(self.read_fbo, self.draw_fbo);
            glViewport(3, 5, 7, 9);
            if let Some(viewport) = gl.viewport_indexed {
                viewport(0, 1.5, 2.5, 30.25, 40.75);
            }
            glScissor(1, 2, 0, 0);
            glDepthFunc(GL_NEVER);
            glStencilFunc(GL_NEVER, 1, 0xFF);
            glCullFace(GL_FRONT_AND_BACK);
            glLogicOp(GL_CLEAR);
            glPolygonMode(GL_FRONT_AND_BACK, GL_LINE);
            glColorMask(0, 1, 0, 1);
            glPixelStorei(GL_UNPACK_ALIGNMENT, 8);
            glPixelStorei(GL_UNPACK_ROW_LENGTH, 77);
            glPixelStorei(GL_UNPACK_SKIP_ROWS, 2);
            glPixelStorei(GL_UNPACK_SKIP_PIXELS, 3);
            glPixelStorei(GL_UNPACK_SWAP_BYTES, 1);
            if let Some(blend) = gl.blend_func_separate {
                blend(GL_ZERO, GL_ONE, GL_DST_COLOR, GL_SRC_ALPHA);
            }
            if let Some(equation) = gl.blend_equation_separate {
                equation(0x800B, 0x8007);
            }
            if let Some(equation) = gl.blend_equation.filter(|_| frame.is_multiple_of(3)) {
                // MULTIPLY_KHR, which only this call takes.
                equation(0x9294);
            }
            if let (Some(blend), Some(enable)) = (gl.blend_func_indexed, gl.enable_indexed) {
                blend(1, GL_ONE, GL_ONE);
                enable(GL_BLEND, 1);
            }
            if let Some(coverage) = gl.sample_coverage {
                coverage(0.0, 0);
            }
            if let Some(mask) = gl.sample_mask {
                mask(0, 0);
            }
            if let Some(control) = gl.clip_control {
                control(0x8CA2, 0x935F);
            }
            if let Some(bind) = gl.bind_vertex_array {
                bind(self.vertex_array);
            }
            if let Some(active) = gl.active_texture {
                active(GL_TEXTURE0 + 3);
                if let Some(bind) = gl.bind_sampler {
                    // Its filter wants mipmaps.
                    bind(3, self.sampler);
                }
            }
            glBindTexture(GL_TEXTURE_2D, self.texture);
            if let Some(bind) = gl.bind_buffer {
                bind(GL_PIXEL_UNPACK_BUFFER, self.buffer);
            }
            if let Some(use_program) = gl.use_program {
                use_program(self.program);
            }
            if let Some(set) = gl.set_subroutines.filter(|_| self.subroutines) {
                set(0x8B31, 1, &((frame % 2) as u32));
            }
            for name in &self.switches {
                glEnable(*name);
            }
            if let (Some(disable), Some(_)) = (gl.disable_indexed, gl.viewport_indexed) {
                disable(GL_SCISSOR_TEST, 1);
            }
            // Errors where the context is core.
            glAlphaFunc(GL_NEVER, 0.5);
            glPolygonStipple([0u8; 128].as_ptr());
            glClipPlane(GL_CLIP_PLANE0, [0.0, 0.0, 0.0, -1.0].as_ptr());
            glPixelTransferf(GL_RED_SCALE, 0.25);
            glPixelTransferf(GL_BLUE_BIAS, 0.5);
            while glGetError() != 0 {}
            if self.feedback
                && let (Some(base), Some(begin)) = (gl.bind_buffer_base, gl.begin_feedback)
            {
                glDisable(GL_RASTERIZER_DISCARD);
                base(GL_TRANSFORM_FEEDBACK_BUFFER, 0, self.buffer);
                if let Some(bind) = gl.bind_buffer {
                    bind(GL_PIXEL_UNPACK_BUFFER, 0);
                }
                begin(GL_POINTS);
            }
            if frame == 100
                && let Some(delete) = gl.delete_program
            {
                // It stays until another one is used.
                delete(self.program);
            }
            if frame == 200
                && !self.feedback
                && let (Some(varyings), Some(link)) = (gl.feedback_varyings, gl.link_program)
            {
                // It fails; the old one stays in use until another one is.
                varyings(self.program, 1, &s!("missing"), 0x8C8C);
                link(self.program);
                self.broken = true;
            }
            let before = self.snapshot();
            match frame % 5 {
                1 => glEnable(0),
                2 => glViewport(0, 0, -1, -1),
                3 => {
                    if let Some(begin) = gl.begin_query {
                        begin(0x8914, 0);
                    }
                }
                4 => glClear(GL_COLOR_BUFFER_BIT),
                _ => {}
            }
            let pending = match (frame % 5, self.gl.bind_framebuffer.is_some()) {
                (1, _) => GL_INVALID_ENUM,
                (2, _) => GL_INVALID_VALUE,
                (3, _) => GL_INVALID_OPERATION,
                (4, true) => 0x0506,
                _ => 0,
            };
            (before, pending)
        }
    }

    /// What the swap (and the hook before it) left different. Back to a plain state for drawing.
    unsafe fn after_swap(
        &mut self,
        (before, pending): (Vec<(String, Vec<f64>)>, u32),
        differences: &mut Vec<String>,
    ) {
        unsafe {
            let gl = self.gl;
            let mut errors = Vec::new();
            for _ in 0..8 {
                match glGetError() {
                    0 => break,
                    error => errors.push(error),
                }
            }
            if errors != Vec::from_iter((pending != 0).then_some(pending)) {
                differences.push(format!("errors {errors:x?} instead of {pending:x}"));
            }
            for ((name, old), (_, new)) in before.iter().zip(self.snapshot()) {
                if *old != new {
                    differences.push(format!("{name}: {old:?} -> {new:?}"));
                }
            }
            if let Some(is_program) = gl.is_program
                && is_program(self.program) == 0
            {
                differences.push("the program is gone".into());
            }

            if self.feedback
                && let Some(end) = gl.end_feedback
            {
                end();
            }
            if let Some(use_program) = gl.use_program {
                use_program(0);
            }
            if self.broken
                && let Some(delete) = gl.delete_program
            {
                delete(self.program);
            }
            if gl
                .is_program
                .is_some_and(|is_program| is_program(self.program) == 0)
            {
                self.make_program();
            }
            for name in &self.switches {
                glDisable(*name);
            }
            self.bind_framebuffers(0, 0);
            glReadBuffer(GL_BACK);
            glDrawBuffer(GL_BACK);
            glPixelTransferf(GL_RED_SCALE, 1.0);
            glPixelTransferf(GL_BLUE_BIAS, 0.0);
            glColorMask(1, 1, 1, 1);
            glPolygonMode(GL_FRONT_AND_BACK, GL_FILL);
            if let Some(bind) = gl.bind_buffer {
                bind(GL_PIXEL_UNPACK_BUFFER, 0);
            }
            while glGetError() != 0 {}
        }
    }
}

/// What is on screen, as PPM.
fn shot(window: HWND, path: &str) {
    unsafe {
        let mut rect = RECT::default();
        let _ = GetClientRect(window, &mut rect);
        let (width, height) = (rect.right as usize, rect.bottom as usize);
        let mut pixels = vec![0u8; width * height * 3];
        glReadBuffer(GL_FRONT);
        glPixelStorei(GL_PACK_ALIGNMENT, 1);
        glReadPixels(
            0,
            0,
            rect.right,
            rect.bottom,
            GL_RGB,
            GL_UNSIGNED_BYTE,
            pixels.as_mut_ptr().cast(),
        );
        glReadBuffer(GL_BACK);
        let mut file = format!("P6\n{width} {height}\n255\n").into_bytes();
        for row in pixels.chunks_exact(width * 3).rev() {
            file.extend_from_slice(row);
        }
        let _ = std::fs::write(path, file);
    }
}

/// A window of the app with its context.
struct Scene {
    window: HWND,
    hdc: HDC,
    context: HGLRC,
    probe: Option<Probe>,
    gdi: bool,
    feedback: bool,
    subroutines: bool,
    still: bool,
    /// The names made so far, if the app chooses them itself.
    own_names: Option<u32>,
    shot: Option<String>,
    frame: u64,
    errors: u64,
    first: String,
}

// Its context is current on one thread at a time.
unsafe impl Send for Scene {}

impl Scene {
    fn swap(&self) {
        unsafe {
            if self.gdi {
                let _ = SwapBuffers(self.hdc);
            } else {
                let _ = wglSwapBuffers(self.hdc);
            }
        }
    }

    /// The next texture and framebuffer, as a game does that counts them itself.
    fn load_own(&mut self) {
        let Some(count) = &mut self.own_names else {
            return;
        };
        unsafe {
            let gl = Gl::load();
            let (Some(bind), Some(exists), Some(delete)) = (
                gl.bind_framebuffer_ext,
                gl.is_framebuffer,
                gl.delete_framebuffers,
            ) else {
                return;
            };
            if *count == 64 {
                for name in 1..=64 {
                    glDeleteTextures(1, &name);
                    delete(1, &name);
                }
                *count = 0;
            }
            *count += 1;
            let name = *count;
            if glIsTexture(name) != 0 || exists(name) != 0 {
                self.errors += 1;
                self.first = format!("name {name} is taken");
            }
            glBindTexture(GL_TEXTURE_2D, name);
            let pixels = [255u8; 64].as_ptr().cast();
            glTexImage2D(
                GL_TEXTURE_2D,
                0,
                GL_RGBA as i32,
                4,
                4,
                0,
                GL_RGBA,
                GL_UNSIGNED_BYTE,
                pixels,
            );
            bind(GL_DRAW_FRAMEBUFFER, name);
            bind(GL_DRAW_FRAMEBUFFER, 0);
        }
    }

    fn present(&mut self, shoot: bool) {
        unsafe {
            self.load_own();
            if !self.still || self.frame.is_multiple_of(30) {
                draw(self.window, self.frame);
            }
            let state = match &mut self.probe {
                Some(probe) => Some(probe.before_swap(self.frame)),
                None => None,
            };
            self.swap();
            if let (Some(probe), Some(state)) = (&mut self.probe, state) {
                let mut differences = Vec::new();
                probe.after_swap(state, &mut differences);
                self.errors += differences.len() as u64;
                if let Some(first) = differences.first().filter(|_| self.first.is_empty()) {
                    self.first = format!("frame {}: {first}", self.frame);
                }
            }
            if let Some(path) = self.shot.as_ref().filter(|_| shoot) {
                shot(self.window, path);
            }
        }
        self.frame += 1;
    }

    /// From a thread that has no context yet and none afterwards.
    fn present_here(&mut self, shoot: bool) {
        unsafe {
            let _ = wglMakeCurrent(self.hdc, self.context);
            self.present(shoot);
            let _ = wglMakeCurrent(HDC::default(), HGLRC::default());
        }
    }

    fn renew(&mut self, kind: Kind) -> Result<(), String> {
        unsafe {
            if !self.context.is_invalid() {
                let _ = wglMakeCurrent(self.hdc, HGLRC::default());
                let _ = wglDeleteContext(self.context);
            }
            self.context = kind.context(self.hdc)?;
            if let Some(probe) = &mut self.probe {
                *probe = Probe::new(self.feedback, self.subroutines);
            }
        }
        Ok(())
    }
}

fn run() -> Result<(), String> {
    let args: Vec<String> = std::env::args().collect();
    let seconds: u64 = args
        .get(1)
        .and_then(|value| value.parse().ok())
        .unwrap_or(5);
    let flag = |name: &str| args.iter().any(|arg| arg == name);
    let value = |name: &str| {
        let index = args.iter().position(|arg| arg == name)?;
        args.get(index + 1)
    };
    let kind = Kind::new(value("--gl").map(String::as_str), flag("--no-error"))?;
    let samples = value("--samples").and_then(|value| value.parse().ok());
    if flag("--no-interop") {
        // Read by the hook inside this process; set before the engine injects it.
        unsafe { std::env::set_var("LATCH_TEST_GL_NO_INTEROP", "1") };
    }
    if value("--gl").is_some_and(|name| name == "2.1") {
        // Drivers answer with a newer compatible context.
        unsafe { std::env::set_var("LATCH_TEST_GL_LEGACY", "1") };
    }
    unsafe {
        let instance = GetModuleHandleW(None).map_err(|error| error.to_string())?;
        RegisterClassW(&WNDCLASSW {
            lpfnWndProc: Some(window_proc),
            hInstance: instance.into(),
            lpszClassName: w!("LatchGlTarget"),
            ..Default::default()
        });
        let scene = |size, shot: Option<String>| -> Result<Scene, String> {
            let (window, hdc) =
                make_window(size, samples.unwrap_or(0), flag("--srgb"), flag("--still"))?;
            let context = kind.context(hdc)?;
            Ok(Scene {
                window,
                hdc,
                context,
                probe: (!flag("--plain"))
                    .then(|| Probe::new(flag("--feedback"), flag("--subroutines"))),
                gdi: flag("--gdi"),
                feedback: flag("--feedback"),
                subroutines: flag("--subroutines"),
                still: flag("--still"),
                own_names: flag("--own-names").then_some(0),
                shot,
                frame: 0,
                errors: 0,
                first: String::new(),
            })
        };
        let awkward = flag("--awkward");
        let mut second = match awkward {
            true => Some(scene(
                (320, 180),
                value("--shot").map(|path| format!("{path}.second")),
            )?),
            false => None,
        };
        let mut main = scene((640, 360), value("--shot").cloned())?;
        let started = std::time::Instant::now();
        let (mut resized, mut recreated, mut reported) = (false, false, 0);
        let line = |main: &Scene, second: &Option<Scene>, resized: bool, recreated: bool| {
            let other = second.as_ref();
            let errors = main.errors + other.map_or(0, |scene| scene.errors);
            let first = other
                .map(|scene| &scene.first)
                .filter(|first| !first.is_empty())
                .unwrap_or(&main.first);
            format!(
                "frames={} state_errors={errors} resized={resized} recreated={recreated} {first}",
                main.frame
            )
        };
        while started.elapsed().as_secs() < seconds {
            let mut message = MSG::default();
            while PeekMessageW(&mut message, None, 0, 0, PM_REMOVE).as_bool() {
                let _ = TranslateMessage(&message);
                DispatchMessageW(&message);
            }
            let elapsed = started.elapsed().as_secs();
            if flag("--resize") && !resized && elapsed >= 3 {
                let (width, height) = outer_size(960, 540);
                let flags = SWP_NOMOVE | SWP_NOZORDER;
                SetWindowPos(main.window, None, 0, 0, width, height, flags)
                    .map_err(|error| error.to_string())?;
                resized = true;
            }
            if flag("--second-context") && !recreated && elapsed >= 3 {
                main.renew(kind)?;
                recreated = true;
            }
            let shoot = elapsed != reported;
            if let Some(second) = &mut second {
                let _ = wglMakeCurrent(HDC::default(), HGLRC::default());
                if main.frame % 16 == 15 {
                    main.swap();
                }
                if main.frame / 60 % 2 == 0 {
                    main.present_here(shoot);
                } else {
                    let main = &mut main;
                    std::thread::scope(|scope| {
                        scope.spawn(move || main.present_here(shoot));
                    });
                }
                second.present_here(shoot);
            } else {
                main.present(shoot);
            }
            if shoot {
                reported = elapsed;
                if let Some(path) = value("--report") {
                    let _ = std::fs::write(path, line(&main, &second, resized, recreated));
                }
            }
            std::thread::sleep(std::time::Duration::from_millis(8));
        }
        let line = line(&main, &second, resized, recreated);
        if let Some(path) = value("--report") {
            let _ = std::fs::write(path, &line);
        }
        eprintln!("gl target {line}");
    }
    Ok(())
}
