//! OpenGL: a context belongs to one thread, so the hook's thread only keeps a copy of the pixels and
//! the thread that presents uploads them, once for each change and a part with each frame. What a draw needs of the context's
//! state is read, changed and put back; what a shader can make irrelevant (samplers, clip planes,
//! clip origin) is left alone.

use std::ffi::{CStr, c_void};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, TryLockError};

use windows::Win32::Foundation::{HWND, RECT};
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM;
use windows::Win32::Graphics::Gdi::{HDC, WindowFromDC};
use windows::Win32::Graphics::OpenGL::{
    DescribePixelFormat, GetPixelFormat, PFD_SWAP_COPY, PIXELFORMATDESCRIPTOR,
};
use windows::Win32::UI::WindowsAndMessaging::GetClientRect;

use super::{Coding, MONITOR_PICTURES, Painter, Render, Stage, active};
use crate::d3d11_hook::qpc_100ns;
use crate::gl_hook::{Wgl, find, wgl};

static STAGE: Stage<OpenGl> = Stage::new();
/// What was made in each context of the game. Never waited for in a present.
static CONTEXTS: Mutex<Vec<Context>> = Mutex::new(Vec::new());
/// A context may have textures to delete when the pictures are hidden.
static HOLDING: AtomicBool = AtomicBool::new(false);

const NOT_SDR: u32 = 0xE000_0014;
const NOT_DRAWABLE: u32 = 0xE000_0015;
const MISSING: u32 = 0xE000_0012;

const INVALID_ENUM: u32 = 0x0500;
const INVALID_VALUE: u32 = 0x0501;
const INVALID_OPERATION: u32 = 0x0502;
const INVALID_FRAMEBUFFER_OPERATION: u32 = 0x0506;
const TRIANGLE_STRIP: u32 = 5;
const SRC_ALPHA_INVERSE: u32 = 0x0303;
const FRONT_AND_BACK: u32 = 0x0408;
const FRONT: u32 = 0x0404;
const BACK_LEFT: u32 = 0x0402;
const BACK: u32 = 0x0405;
const FILL: i32 = 0x1B02;
const POLYGON_MODE: u32 = 0x0B40;
const VIEWPORT: u32 = 0x0BA2;
const BLEND: u32 = 0x0BE2;
const DRAW_BUFFER: u32 = 0x0C01;
const READ_BUFFER: u32 = 0x0C02;
const SCISSOR_TEST: u32 = 0x0C11;
const COLOR_WRITEMASK: u32 = 0x0C23;
const DOUBLEBUFFER: u32 = 0x0C32;
const RED_SCALE: u32 = 0x0D14;
const TEXTURE_2D: u32 = 0x0DE1;
const UNSIGNED_BYTE: u32 = 0x1401;
const VERSION: u32 = 0x1F02;
const NEAREST: i32 = 0x2600;
const TEXTURE_MAG_FILTER: u32 = 0x2800;
const TEXTURE_MIN_FILTER: u32 = 0x2801;
const TEXTURE_MAX_LEVEL: u32 = 0x813D;
const FUNC_ADD: i32 = 0x8006;
const BLEND_EQUATION_RGB: u32 = 0x8009;
const BLEND_EQUATION_ALPHA: u32 = 0x883D;
const RGBA8: i32 = 0x8058;
const RGBA16: i32 = 0x805B;
const TEXTURE_BINDING_2D: u32 = 0x8069;
const BLEND_DST_RGB: u32 = 0x80C8;
const BLEND_SRC_RGB: u32 = 0x80C9;
const BLEND_DST_ALPHA: u32 = 0x80CA;
const BLEND_SRC_ALPHA: u32 = 0x80CB;
const BGRA: u32 = 0x80E1;
const COMPONENT_TYPE: u32 = 0x8211;
const CONTEXT_FLAGS: u32 = 0x821E;
const NO_ERROR: i32 = 8;
const ACTIVE_TEXTURE: u32 = 0x84E0;
const TEXTURE0: i32 = 0x84C0;
const VERTEX_ARRAY_BINDING: u32 = 0x85B5;
const PIXEL_UNPACK_BUFFER: u32 = 0x88EC;
const PIXEL_UNPACK_BUFFER_BINDING: u32 = 0x88EF;
const SAMPLES_PASSED: u32 = 0x8914;
const FRAGMENT_SHADER: u32 = 0x8B30;
const VERTEX_SHADER: u32 = 0x8B31;
const DELETE_STATUS: u32 = 0x8B80;
const LINK_STATUS: u32 = 0x8B82;
const CURRENT_PROGRAM: u32 = 0x8B8D;
const DRAW_FRAMEBUFFER_BINDING: u32 = 0x8CA6;
const READ_FRAMEBUFFER: u32 = 0x8CA8;
const READ_FRAMEBUFFER_BINDING: u32 = 0x8CAA;
const COLOR_ATTACHMENT: u32 = 0x8CE0;
const RASTERIZER_DISCARD: u32 = 0x8C89;
const ACTIVE_SUBROUTINE_UNIFORMS: u32 = 0x8DE6;
const FEEDBACK_PAUSED: u32 = 0x8E23;
const FEEDBACK_ACTIVE: u32 = 0x8E24;
const PROFILE_MASK: u32 = 0x9126;
const COMPATIBILITY: i32 = 2;
const DRAW_FRAMEBUFFER: u32 = 0x8CA9;
const FRAMEBUFFER_SRGB: u32 = 0x8DB9;
const FLOAT: i32 = 0x1406;
const SAMPLES: u32 = 0x80A9;

/// Uploaded with one frame at most, about 0.3 ms: larger pictures take a few, while the old one stays.
/// Smaller parts gain little, each costs 0.1 ms by itself.
const UPLOAD_BYTES: u32 = 1 << 20;
/// Draws in a context after which only those with an upload are checked for errors: asking makes the
/// thread that presents wait for the driver's.
const CHECKED: u32 = 60;

/// Everything that could keep the picture from the back buffer or change its colours. Those that a
/// context does not know are sorted out when it is first seen.
const SWITCHES: [u32; 12] = [
    0x0B41, // POLYGON_SMOOTH
    0x0B42, // POLYGON_STIPPLE
    0x0B44, // CULL_FACE
    0x0B71, // DEPTH_TEST
    0x0B90, // STENCIL_TEST
    0x0BC0, // ALPHA_TEST
    0x0BF2, // COLOR_LOGIC_OP
    0x8890, // DEPTH_BOUNDS_TEST_EXT
    0x8C89, // RASTERIZER_DISCARD
    0x8DB9, // FRAMEBUFFER_SRGB: the picture is blended in sRGB codes, as with the other APIs
    0x8F9D, // PRIMITIVE_RESTART: some drivers also look for its index in unindexed draws
    0x9346, // CONSERVATIVE_RASTERIZATION_NV
];

/// The same for a back buffer with several samples.
const SAMPLE_SWITCHES: [u32; 4] = [
    0x809E, // SAMPLE_ALPHA_TO_COVERAGE
    0x809F, // SAMPLE_ALPHA_TO_ONE
    0x80A0, // SAMPLE_COVERAGE
    0x8E51, // SAMPLE_MASK
];

/// Those that can have subroutines; the last one came with OpenGL 4.3.
const STAGES: [u32; 6] = [
    VERTEX_SHADER,
    FRAGMENT_SHADER,
    0x8DD9,
    0x8E87,
    0x8E88,
    0x91B9,
];

/// How pixels are read from memory, with the values for tightly packed ones.
const UNPACK: [(u32, i32); 5] = [
    (0x0CF0, 0), // UNPACK_SWAP_BYTES
    (0x0CF2, 0), // UNPACK_ROW_LENGTH
    (0x0CF3, 0), // UNPACK_SKIP_ROWS
    (0x0CF4, 0), // UNPACK_SKIP_PIXELS
    (0x0CF5, 4), // UNPACK_ALIGNMENT
];
/// The same for the pixel transfer of contexts that are not core.
const TRANSFER: [(u32, f32); 9] = [
    (0x0D10, 0.0), // MAP_COLOR
    (RED_SCALE, 1.0),
    (0x0D15, 0.0), // RED_BIAS
    (0x0D18, 1.0), // GREEN_SCALE
    (0x0D19, 0.0), // GREEN_BIAS
    (0x0D1A, 1.0), // BLUE_SCALE
    (0x0D1B, 0.0), // BLUE_BIAS
    (0x0D1C, 1.0), // ALPHA_SCALE
    (0x0D1D, 0.0), // ALPHA_BIAS
];

/// The viewport is the picture. Constant clip distances make the game's clip planes irrelevant.
const VERTEX: &CStr = c"
#if __VERSION__ >= 130
out float gl_ClipDistance[8];
void main() {
    for (int i = 0; i < 8; i++) gl_ClipDistance[i] = 1.0;
    gl_Position = vec4(vec2(gl_VertexID & 1, gl_VertexID >> 1) * 2.0 - 1.0, 0.5, 1.0);
}
#else
void main() {
    gl_ClipVertex = vec4(0.0);
    gl_Position = vec4(gl_Vertex.xy, 0.5, 1.0);
}
#endif
";
/// By window position, which does not depend on the game's clip origin.
const FRAGMENT: &CStr = c"
uniform sampler2D picture;
// Left, bottom, width, height.
uniform vec4 place;
#if __VERSION__ >= 130
out vec4 color;
void main() {
    vec2 texel = gl_FragCoord.xy - place.xy;
    color = texelFetch(picture, ivec2(texel.x, place.w - texel.y), 0);
}
#else
void main() {
    vec2 texel = gl_FragCoord.xy - place.xy;
    gl_FragColor = texture2D(picture, vec2(texel.x, place.w - texel.y) / place.zw);
}
#endif
";

macro_rules! functions {
    (
        required { $($field:ident = $name:literal ($($arg:ty),*) $(-> $ret:ty)?;)* }
        optional { $($maybe:ident = $other:literal ($($type:ty),*) $(-> $back:ty)?;)* }
    ) => {
        /// Entry points of one context.
        #[derive(Clone, Copy)]
        pub(crate) struct Gl {
            $($field: unsafe extern "system" fn($($arg),*) $(-> $ret)?,)*
            $($maybe: Option<unsafe extern "system" fn($($type),*) $(-> $back)?>,)*
        }

        impl Gl {
            pub(crate) unsafe fn load(wgl: &Wgl) -> Option<Self> {
                let any = |name: &CStr| find(wgl, name, false).or_else(|| find(wgl, name, true));
                Some(Self {
                    $($field: std::mem::transmute::<
                        *mut c_void,
                        unsafe extern "system" fn($($arg),*) $(-> $ret)?,
                    >(any($name)?),)*
                    $($maybe: any($other).map(|function| {
                        std::mem::transmute::<
                            *mut c_void,
                            unsafe extern "system" fn($($type),*) $(-> $back)?,
                        >(function)
                    }),)*
                })
            }
        }
    };
}

functions! {
    required {
        get_error = c"glGetError"() -> u32;
        get_integerv = c"glGetIntegerv"(u32, *mut i32);
        get_floatv = c"glGetFloatv"(u32, *mut f32);
        get_string = c"glGetString"(u32) -> *const u8;
        is_enabled = c"glIsEnabled"(u32) -> u8;
        enable = c"glEnable"(u32);
        disable = c"glDisable"(u32);
        viewport = c"glViewport"(i32, i32, i32, i32);
        color_mask = c"glColorMask"(u8, u8, u8, u8);
        polygon_mode = c"glPolygonMode"(u32, u32);
        draw_buffer = c"glDrawBuffer"(u32);
        read_buffer = c"glReadBuffer"(u32);
        draw_arrays = c"glDrawArrays"(u32, i32, i32);
        gen_textures = c"glGenTextures"(i32, *mut u32);
        is_texture = c"glIsTexture"(u32) -> u8;
        delete_textures = c"glDeleteTextures"(i32, *const u32);
        bind_texture = c"glBindTexture"(u32, u32);
        tex_parameteri = c"glTexParameteri"(u32, u32, i32);
        tex_image = c"glTexImage2D"(u32, i32, i32, i32, i32, i32, u32, u32, *const c_void);
        tex_sub_image = c"glTexSubImage2D"(u32, i32, i32, i32, i32, i32, u32, u32, *const c_void);
        pixel_storei = c"glPixelStorei"(u32, i32);
        bind_buffer = c"glBindBuffer"(u32, u32);
        begin_query = c"glBeginQuery"(u32, u32);
        blend_func = c"glBlendFuncSeparate"(u32, u32, u32, u32);
        blend_equation = c"glBlendEquationSeparate"(u32, u32);
        blend_equation_both = c"glBlendEquation"(u32);
        create_shader = c"glCreateShader"(u32) -> u32;
        shader_source = c"glShaderSource"(u32, i32, *const *const i8, *const i32);
        compile_shader = c"glCompileShader"(u32);
        delete_shader = c"glDeleteShader"(u32);
        create_program = c"glCreateProgram"() -> u32;
        attach_shader = c"glAttachShader"(u32, u32);
        link_program = c"glLinkProgram"(u32);
        delete_program = c"glDeleteProgram"(u32);
        get_programiv = c"glGetProgramiv"(u32, u32, *mut i32);
        use_program = c"glUseProgram"(u32);
        get_uniform_location = c"glGetUniformLocation"(u32, *const i8) -> i32;
        uniform1i = c"glUniform1i"(i32, i32);
        uniform4f = c"glUniform4f"(i32, f32, f32, f32, f32);
    }
    optional {
        rect = c"glRecti"(i32, i32, i32, i32);
        pixel_transfer = c"glPixelTransferf"(u32, f32);
        gen_vertex_arrays = c"glGenVertexArrays"(i32, *mut u32);
        delete_vertex_arrays = c"glDeleteVertexArrays"(i32, *const u32);
        bind_vertex_array = c"glBindVertexArray"(u32);
        bind_framebuffer = c"glBindFramebuffer"(u32, u32);
        bind_framebuffer_ext = c"glBindFramebufferEXT"(u32, u32);
        gen_framebuffers = c"glGenFramebuffers"(i32, *mut u32);
        delete_framebuffers = c"glDeleteFramebuffers"(i32, *const u32);
        is_framebuffer = c"glIsFramebuffer"(u32) -> u8;
        framebuffer_texture = c"glFramebufferTexture2D"(u32, u32, u32, u32, i32);
        blit = c"glBlitFramebuffer"(i32, i32, i32, i32, i32, i32, i32, i32, u32, u32);
        get_program_stage = c"glGetProgramStageiv"(u32, u32, u32, *mut i32);
        clear = c"glClear"(u32);
        get_attachment = c"glGetFramebufferAttachmentParameteriv"(u32, u32, u32, *mut i32);
        // For one draw buffer or viewport: the plain ones would change those of all.
        is_enabled_indexed = c"glIsEnabledi"(u32, u32) -> u8;
        enable_indexed = c"glEnablei"(u32, u32);
        disable_indexed = c"glDisablei"(u32, u32);
        color_mask_indexed = c"glColorMaski"(u32, u8, u8, u8, u8);
        blend_func_indexed = c"glBlendFuncSeparatei"(u32, u32, u32, u32, u32);
        blend_equation_indexed = c"glBlendEquationSeparatei"(u32, u32, u32);
        blend_equation_both_indexed = c"glBlendEquationi"(u32, u32);
        viewport_indexed = c"glViewportIndexedf"(u32, f32, f32, f32, f32);
    }
}

impl Gl {
    unsafe fn integer(&self, name: u32) -> i32 {
        self.integers::<1>(name)[0]
    }

    /// Room for more than asked for: some drivers write more than the specification says.
    unsafe fn integers<const N: usize>(&self, name: u32) -> [i32; N] {
        let mut values = [0; 16];
        (self.get_integerv)(name, values.as_mut_ptr());
        std::array::from_fn(|index| values[index])
    }

    unsafe fn floats<const N: usize>(&self, name: u32) -> [f32; N] {
        let mut values = [0.0; 16];
        (self.get_floatv)(name, values.as_mut_ptr());
        std::array::from_fn(|index| values[index])
    }

    /// Major and minor; `None` for OpenGL ES, which says so before the number.
    unsafe fn version(&self) -> Option<(u32, u32)> {
        let text = (self.get_string)(VERSION);
        if text.is_null() {
            return None;
        }
        let text = CStr::from_ptr(text.cast()).to_str().ok()?;
        let mut numbers = text.split(['.', ' ']).map(|number| number.parse().ok());
        Some((numbers.next()??, numbers.next()??))
    }

    /// The game may use names that it never asked the driver for, usually from 1 up. What the driver
    /// hands out would collide with them.
    unsafe fn names_are_free(&self) -> bool {
        match self.version() {
            Some(version) if version >= (3, 2) => self.integer(PROFILE_MASK) & COMPATIBILITY != 0,
            Some(version) => version < (3, 1),
            None => false,
        }
    }

    /// A new texture, left bound.
    pub(crate) unsafe fn new_texture(&self) -> u32 {
        let free = self.names_are_free().then(|| unused(self.is_texture));
        let name = free.flatten().unwrap_or_else(|| {
            let mut name = 0;
            (self.gen_textures)(1, &mut name);
            name
        });
        (self.bind_texture)(TEXTURE_2D, name);
        name
    }

    /// A new framebuffer, left bound for drawing. 0 if there are none.
    pub(crate) unsafe fn new_framebuffer(&self) -> u32 {
        // Only the call of the extension takes any name.
        if let (Some(bind), Some(exists)) = (self.bind_framebuffer_ext, self.is_framebuffer)
            && self.names_are_free()
            && let Some(name) = unused(exists)
        {
            bind(DRAW_FRAMEBUFFER, name);
            if exists(name) != 0 {
                return name;
            }
            (self.get_error)();
        }
        let mut name = 0;
        if let Some(generate) = self.gen_framebuffers {
            generate(1, &mut name);
            self.bind_draw_framebuffer(name);
        }
        name
    }

    /// Viewports and their scissor tests are apart.
    pub(crate) fn has_viewports(&self) -> bool {
        self.viewport_indexed.is_some()
    }

    /// The plain question can be answered for all draw buffers together (NVIDIA).
    pub(crate) unsafe fn is_on(&self, name: u32, indexed: bool) -> bool {
        match self.is_enabled_indexed.filter(|_| indexed) {
            Some(is_enabled) => is_enabled(name, 0) != 0,
            None => (self.is_enabled)(name) != 0,
        }
    }

    /// `indexed`: the first draw buffer or viewport only, where they are apart.
    pub(crate) unsafe fn switch(&self, name: u32, on: bool, indexed: bool) {
        match (on, self.enable_indexed, self.disable_indexed) {
            (true, Some(enable), _) if indexed => enable(name, 0),
            (false, _, Some(disable)) if indexed => disable(name, 0),
            (true, ..) => (self.enable)(name),
            (false, ..) => (self.disable)(name),
        }
    }

    unsafe fn set_viewport(&self, [x, y, width, height]: [f32; 4]) {
        match self.viewport_indexed {
            Some(viewport) => viewport(0, x, y, width, height),
            None => (self.viewport)(x as i32, y as i32, width as i32, height as i32),
        }
    }

    unsafe fn set_color_mask(&self, mask: [i32; 4]) {
        let [red, green, blue, alpha] = mask.map(|on| u8::from(on != 0));
        match self.color_mask_indexed {
            Some(color_mask) => color_mask(0, red, green, blue, alpha),
            None => (self.color_mask)(red, green, blue, alpha),
        }
    }

    unsafe fn set_blend(&self, function: [i32; 4], equation: [i32; 2]) {
        let [source, target, source_alpha, target_alpha] = function.map(|value| value as u32);
        let [color, alpha] = equation.map(|value| value as u32);
        let indexed = self.blend_func_indexed.zip(self.blend_equation_indexed);
        match indexed {
            Some((function, _)) => function(0, source, target, source_alpha, target_alpha),
            None => (self.blend_func)(source, target, source_alpha, target_alpha),
        }
        // The advanced equations are only accepted for both together.
        match (indexed, self.blend_equation_both_indexed) {
            (Some(_), Some(both)) if color == alpha => both(0, color),
            (Some((_, separate)), _) => separate(0, color, alpha),
            (None, _) if color == alpha => (self.blend_equation_both)(color),
            (None, _) => (self.blend_equation)(color, alpha),
        }
    }

    unsafe fn bind_draw_framebuffer(&self, name: u32) {
        if let Some(bind) = self.bind_framebuffer.or(self.bind_framebuffer_ext) {
            bind(DRAW_FRAMEBUFFER, name);
        }
    }

    unsafe fn bind_read_framebuffer(&self, name: u32) {
        if let Some(bind) = self.bind_framebuffer {
            bind(READ_FRAMEBUFFER, name);
        }
    }

    /// From one framebuffer to the same place in the other.
    unsafe fn copy(&self, [left, bottom, right, top]: [i32; 4]) {
        if let Some(blit) = self.blit {
            blit(
                left, bottom, right, top, left, bottom, right, top, 0x4000, 0x2600,
            );
        }
    }

    unsafe fn set_polygon_mode(&self, [front, back]: [i32; 2]) {
        // Core contexts have one mode, and some drivers then write only that.
        if front == back || back == 0 {
            (self.polygon_mode)(FRONT_AND_BACK, front as u32);
        } else {
            (self.polygon_mode)(FRONT, front as u32);
            (self.polygon_mode)(BACK, back as u32);
        }
    }
}

/// A name that nothing has, far from those that games count up from 1.
unsafe fn unused(exists: unsafe extern "system" fn(u32) -> u8) -> Option<u32> {
    (0x7FFF_0000..0x7FFF_FF00)
        .rev()
        .find(|name| exists(*name) == 0)
}

/// Errors that the game has not asked for yet, so that those of our own calls can be told apart.
#[derive(Default)]
struct GameErrors([u32; 4]);

impl GameErrors {
    unsafe fn take(gl: &Gl) -> Self {
        let mut errors = Self::default();
        // A driver has one flag or a few; a lost context reports errors without end.
        for error in &mut errors.0 {
            *error = (gl.get_error)();
            if *error == 0 {
                break;
            }
        }
        errors
    }

    /// OpenGL has no call to set an error: makes the same mistakes again.
    /// shortcut: OUT_OF_MEMORY and the stack errors cannot be made on purpose and are lost.
    unsafe fn give_back(self, gl: &Gl) {
        for error in self.0 {
            match error {
                INVALID_ENUM => (gl.enable)(0),
                INVALID_VALUE => (gl.viewport)(0, 0, -1, -1),
                INVALID_OPERATION => (gl.begin_query)(SAMPLES_PASSED, 0),
                INVALID_FRAMEBUFFER_OPERATION => {
                    let (Some(generate), Some(delete), Some(clear)) =
                        (gl.gen_framebuffers, gl.delete_framebuffers, gl.clear)
                    else {
                        continue;
                    };
                    let bound = gl.integer(DRAW_FRAMEBUFFER_BINDING) as u32;
                    let mut empty = 0;
                    generate(1, &mut empty);
                    gl.bind_draw_framebuffer(empty);
                    clear(0x4000);
                    gl.bind_draw_framebuffer(bound);
                    delete(1, &empty);
                }
                _ => {}
            }
        }
    }
}

/// Runs `work` in the current context without losing the errors that the game has pending.
pub(crate) unsafe fn keeping_errors<T>(gl: &Gl, work: impl FnOnce() -> T) -> T {
    let errors = GameErrors::take(gl);
    let result = work();
    errors.give_back(gl);
    result
}

pub struct OpenGl;

/// A copy of the pixels; `number` tells whether a texture has them.
#[derive(Clone)]
pub struct Pixels {
    number: u64,
    bytes: Arc<Vec<u8>>,
}

impl PartialEq for Pixels {
    fn eq(&self, other: &Self) -> bool {
        self.number == other.number
    }
}

/// Those in use and the free ones, so that the thread that presents never frees memory between
/// pictures.
type Copies = Mutex<Vec<Arc<Vec<u8>>>>;

impl Painter for OpenGl {
    type Target = ();
    type Pipeline = Copies;
    type Image = Pixels;

    fn coding(_: &(), _white_nits: u32, _hdr10: bool) -> Option<Coding> {
        Some(Coding::Srgb)
    }

    unsafe fn build(_: &(), _coding: Coding) -> Result<Copies, u32> {
        Ok(Copies::default())
    }

    unsafe fn upload(
        copies: &Copies,
        _width: u32,
        _height: u32,
        pixels: &[u8],
    ) -> Result<Pixels, u32> {
        static NUMBER: AtomicU64 = AtomicU64::new(1);
        let mut copies = copies.lock().map_err(|_| MISSING)?;
        let free = copies
            .iter()
            .position(|copy| Arc::strong_count(copy) == 1)
            .map(|index| copies.swap_remove(index));
        let mut copy = free.unwrap_or_default();
        match Arc::get_mut(&mut copy) {
            Some(bytes) => {
                bytes.clear();
                bytes.extend_from_slice(pixels);
            }
            None => copy = Arc::new(pixels.to_vec()),
        }
        copies.push(copy.clone());
        Ok(Pixels {
            number: NUMBER.fetch_add(1, Ordering::Relaxed),
            bytes: copy,
        })
    }
}

#[derive(Default)]
struct Texture {
    name: u32,
    width: u32,
    height: u32,
}

/// One of the pictures in one context.
#[derive(Default)]
struct Slot {
    texture: Texture,
    /// What `texture` holds, by `Pixels::number`, and where it was drawn last.
    holds: Option<(u64, [i32; 2])>,
    next: Texture,
    filling: Option<super::Image<Pixels>>,
    /// Rows of `filling` that are in `next`.
    rows: u32,
}

/// What the pictures cover, for a back buffer that keeps its content: put back after the swap, or a
/// game that swaps again or redraws only a part would record the pictures and get them twice.
#[derive(Default)]
struct Under {
    framebuffer: u32,
    /// As large as the window, so that everything has the same place in both.
    texture: u32,
    size: [i32; 2],
    /// Left, bottom, right, top.
    areas: Vec<[i32; 4]>,
}

struct Context {
    handle: usize,
    /// Or why nothing can be drawn in this context.
    parts: Result<Parts, u32>,
}

struct Parts {
    gl: Gl,
    program: u32,
    /// Uniforms.
    picture: i32,
    place: i32,
    unit: i32,
    /// 0 before OpenGL 3, where a rectangle needs none.
    vertex_array: u32,
    /// Those of `SWITCHES` that exist here.
    switches: Vec<u32>,
    transfer: bool,
    /// Whether transform feedback runs can be asked; else an error tells.
    feedback: bool,
    /// How many of `STAGES` can have subroutines here.
    stages: usize,
    /// The program that the game had at the last swap, and whether it has subroutine uniforms.
    subroutines: (u32, bool),
    /// For a back buffer that keeps its content.
    under: Option<Under>,
    slots: [Slot; MONITOR_PICTURES],
    /// The next draws to check for errors.
    unchecked: u32,
}

/// Before the swap, on the thread that presents, after the capture. `main`: of the main window.
/// Returns whether `after_swap` has something to do.
pub(crate) unsafe fn on_swap(hdc: HDC, window: HWND, main: bool) -> bool {
    if !active() {
        STAGE.release();
        if HOLDING.load(Ordering::Relaxed) {
            release();
        }
        return false;
    }
    if !main {
        return false;
    }
    let start = qpc_100ns();
    let Some(wgl) = wgl() else {
        return false;
    };
    let handle = (wgl.current_context)();
    // Without a context, or with that of another window, there is nothing to draw with.
    let drawing_on = (wgl.current_dc)();
    if handle.is_null() || (drawing_on != hdc && WindowFromDC(drawing_on) != window) {
        return false;
    }
    let mut rect = RECT::default();
    if GetClientRect(window, &mut rect).is_err() || rect.bottom <= 0 {
        return false;
    }
    let mut covered = false;
    let size = [rect.right, rect.bottom];
    STAGE.present(start, |render| {
        draw(render, wgl, hdc, handle, size, &mut covered)
    });
    covered
}

/// Takes the pictures out of a back buffer that kept them.
pub(crate) unsafe fn after_swap() {
    let Some(wgl) = wgl() else {
        return;
    };
    let handle = (wgl.current_context)() as usize;
    if let Ok(mut contexts) = CONTEXTS.try_lock()
        && let Some(context) = contexts.iter_mut().find(|known| known.handle == handle)
        && let Ok(parts) = &mut context.parts
    {
        parts.uncover();
    }
}

/// The pictures went: their textures go too, once their context is current. The program stays, it
/// takes long to make.
unsafe fn release() {
    let Some(wgl) = wgl() else {
        return;
    };
    let handle = (wgl.current_context)() as usize;
    let Ok(mut contexts) = CONTEXTS.try_lock() else {
        return;
    };
    let mut holding = false;
    for context in contexts.iter_mut() {
        let Ok(parts) = &mut context.parts else {
            continue;
        };
        if context.handle == handle {
            let errors = GameErrors::take(&parts.gl);
            parts.delete_textures();
            errors.give_back(&parts.gl);
        }
        holding |= parts.slots.iter().any(Slot::is_used);
    }
    HOLDING.store(holding, Ordering::Relaxed);
}

/// Before the game deletes a context: its handle can come back for another one. Not for a present:
/// it waits for a picture that is being drawn.
// At the end of a process the thread that presents may be gone in the middle of its work.
pub(crate) unsafe fn context_deleted(handle: *mut c_void, current: bool) {
    let mut contexts = loop {
        if super::RtlDllShutdownInProgress() != 0 {
            return;
        }
        match CONTEXTS.try_lock() {
            Ok(contexts) => break contexts,
            Err(TryLockError::Poisoned(error)) => break error.into_inner(),
            Err(TryLockError::WouldBlock) => {
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
        }
    };
    let Some(index) = contexts
        .iter()
        .position(|context| context.handle == handle as usize)
    else {
        return;
    };
    // If it is not current they go with it, unless the game shares its objects.
    if let Ok(mut parts) = contexts.swap_remove(index).parts
        && current
    {
        parts.delete();
    }
}

unsafe fn draw(
    render: &mut Render<OpenGl>,
    wgl: &Wgl,
    hdc: HDC,
    handle: *mut c_void,
    window: [i32; 2],
    covered: &mut bool,
) -> Result<bool, u32> {
    // The pixels are in memory and fit every context.
    let key = (1, DXGI_FORMAT_B8G8R8A8_UNORM.0 as u32);
    let Some(picture) = render.picture(&STAGE, key, || ()) else {
        return Ok(false);
    };
    let Ok(mut contexts) = CONTEXTS.try_lock() else {
        return Ok(false);
    };
    let handle = handle as usize;
    let known = contexts.iter().position(|context| context.handle == handle);
    let index = known.unwrap_or_else(|| {
        let parts = Parts::new(wgl, hdc);
        contexts.push(Context { handle, parts });
        contexts.len() - 1
    });
    let parts = match &mut contexts[index].parts {
        Ok(parts) => parts,
        Err(code) => return Err(*code),
    };
    HOLDING.store(true, Ordering::Relaxed);
    let mut pictures = picture.images.iter().zip(&parts.slots);
    if pictures.any(|(image, slot)| slot.needs(image.as_ref())) {
        parts.unchecked = parts.unchecked.max(1);
    }
    let checked = parts.unchecked > 0;
    let errors = (checked || !parts.feedback).then(|| GameErrors::take(&parts.gl));
    let drawn = parts.draw(&picture.images, window);
    let error = if checked { (parts.gl.get_error)() } else { 0 };
    parts.unchecked = parts.unchecked.saturating_sub(1);
    if error != 0 {
        parts.delete();
    }
    if let Some(errors) = errors {
        errors.give_back(&parts.gl);
    }
    if error != 0 {
        contexts[index].parts = Err(error);
        return Err(error);
    }
    *covered = drawn && parts.under.is_some();
    Ok(drawn)
}

impl Parts {
    /// Leaves the context as it was, with its errors.
    unsafe fn new(wgl: &Wgl, hdc: HDC) -> Result<Self, u32> {
        let gl = Gl::load(wgl).ok_or(MISSING)?;
        let errors = GameErrors::take(&gl);
        let made = Self::check(&gl).and_then(|found| Ok((found, link(&gl, found.0)?)));
        let ((version, samples), program) = match made {
            Ok(made) => made,
            Err(code) => {
                GameErrors::take(&gl);
                errors.give_back(&gl);
                return Err(code);
            }
        };
        let mut vertex_array = 0;
        if let Some(generate) = gl.gen_vertex_arrays.filter(|_| version >= (3, 0)) {
            generate(1, &mut vertex_array);
        }
        let error = (gl.get_error)();
        let known = |name: &u32| {
            (gl.is_enabled)(*name);
            (gl.get_error)() == 0
        };
        let switches = SWITCHES
            .into_iter()
            .chain(SAMPLE_SWITCHES.into_iter().filter(|_| samples > 0))
            .filter(known)
            .collect();
        gl.floats::<1>(RED_SCALE);
        let transfer = (gl.get_error)() == 0;
        gl.integer(FEEDBACK_ACTIVE);
        let feedback = (gl.get_error)() == 0;
        // shortcut: most formats exchange the two buffers instead (every usual one with NVIDIA). A game
        // that then does not redraw everything gets the pictures back two swaps later; taking them out
        // there would cost every game two copies a frame. With several samples a copy loses them.
        let keeps = version >= (3, 0) && samples == 0 && gl.blit.is_some() && swap_copies(hdc);
        let stages = match gl.get_program_stage {
            Some(_) if version >= (4, 3) => STAGES.len(),
            Some(_) if version >= (4, 0) => STAGES.len() - 1,
            _ => 0,
        };
        let mut parts = Self {
            picture: (gl.get_uniform_location)(program, c"picture".as_ptr()),
            place: (gl.get_uniform_location)(program, c"place".as_ptr()),
            unit: 0,
            program,
            vertex_array,
            switches,
            transfer,
            feedback,
            stages,
            subroutines: (0, false),
            under: keeps.then(Under::default),
            slots: Default::default(),
            unchecked: CHECKED,
            gl,
        };
        if error != 0 {
            parts.delete();
        }
        errors.give_back(&parts.gl);
        if error != 0 { Err(error) } else { Ok(parts) }
    }

    /// Version and samples, if the context can be drawn on.
    unsafe fn check(gl: &Gl) -> Result<((u32, u32), i32), u32> {
        let Some(mut version) = gl.version() else {
            return Err(NOT_DRAWABLE);
        };
        // What is unknown here is found out by making errors, which is undefined without them.
        if version >= (3, 0) && gl.integer(CONTEXT_FLAGS) & NO_ERROR != 0 {
            return Err(NOT_DRAWABLE);
        }
        // Test override: draw as in an old context.
        if std::env::var_os("LATCH_TEST_GL_LEGACY").is_some() {
            version = version.min((2, 1));
        }
        let modern = version >= (3, 0);
        let complete = if modern {
            gl.gen_vertex_arrays.is_some() && gl.bind_vertex_array.is_some()
        } else {
            gl.rect.is_some()
        };
        if version < (2, 1) || !complete {
            return Err(NOT_DRAWABLE);
        }
        // These are answered for the framebuffer that is bound.
        let bound = gl.integer(DRAW_FRAMEBUFFER_BINDING) as u32;
        gl.bind_draw_framebuffer(0);
        let double = gl.integer(DOUBLEBUFFER) != 0;
        let samples = gl.integer(SAMPLES);
        let mut kind = 0;
        if let Some(attachment) = gl.get_attachment.filter(|_| modern) {
            attachment(DRAW_FRAMEBUFFER, BACK_LEFT, COMPONENT_TYPE, &mut kind);
        }
        gl.bind_draw_framebuffer(bound);
        if !double {
            return Err(NOT_DRAWABLE);
        }
        // shortcut: a back buffer in linear light (HDR) needs the shader that the other APIs have.
        if kind == FLOAT {
            return Err(NOT_SDR);
        }
        Ok((version, samples))
    }

    unsafe fn delete_textures(&mut self) {
        for slot in &mut self.slots {
            for name in [slot.texture.name, slot.next.name] {
                if name != 0 {
                    (self.gl.delete_textures)(1, &name);
                }
            }
            *slot = Slot::default();
        }
        if let Some(under) = &mut self.under
            && under.framebuffer != 0
        {
            if let Some(delete) = self.gl.delete_framebuffers {
                delete(1, &under.framebuffer);
            }
            (self.gl.delete_textures)(1, &under.texture);
            *under = Under::default();
        }
    }

    unsafe fn delete(&mut self) {
        self.delete_textures();
        (self.gl.delete_program)(self.program);
        if let Some(delete) = self
            .gl
            .delete_vertex_arrays
            .filter(|_| self.vertex_array != 0)
        {
            delete(1, &self.vertex_array);
        }
    }

    /// Whether the game's program can be made the current one again, with all its state.
    unsafe fn can_return_to(&mut self, program: u32) -> bool {
        let gl = &self.gl;
        // Deleted, it would be gone as soon as it is not the current one any more; after a failed link
        // the old one still runs, but cannot be taken into use.
        for (status, wanted) in [(DELETE_STATUS, 0), (LINK_STATUS, 1)] {
            let mut value = 0;
            (gl.get_programiv)(program, status, &mut value);
            if value != wanted {
                return false;
            }
        }
        // Every change of the program resets the subroutine uniforms.
        // shortcut: not noticed in a program that is linked anew or in a program pipeline.
        if let Some(get) = gl.get_program_stage
            && self.subroutines.0 != program
        {
            let has = STAGES[..self.stages].iter().any(|stage| {
                let mut count = 0;
                get(program, *stage, ACTIVE_SUBROUTINE_UNIFORMS, &mut count);
                count > 0
            });
            self.subroutines = (program, has);
        }
        !self.subroutines.1
    }

    /// `false`: the context is in the middle of something that forbids it. Conditional rendering can
    /// drop the pictures, an occlusion query counts them and a display list records them: no game is
    /// known to swap in the middle of those.
    unsafe fn draw(&mut self, images: &super::Images<Pixels>, window: [i32; 2]) -> bool {
        let program = self.gl.integer(CURRENT_PROGRAM) as u32;
        if program != 0 && !self.can_return_to(program) {
            return false;
        }
        let gl = &self.gl;
        if self.feedback && gl.integer(FEEDBACK_ACTIVE) != 0 && gl.integer(FEEDBACK_PAUSED) == 0 {
            return false;
        }
        // Everything is asked before anything is changed: each question waits for the driver's thread
        // to finish what it was given.
        let framebuffer = gl.integer(DRAW_FRAMEBUFFER_BINDING) as u32;
        if framebuffer != 0 {
            gl.bind_draw_framebuffer(0);
        }
        let draw_buffer = gl.integer(DRAW_BUFFER) as u32;
        let mut switched = 0u32;
        for (index, name) in self.switches.iter().enumerate() {
            switched |= u32::from((gl.is_enabled)(*name) != 0) << index;
        }
        let viewports = gl.has_viewports();
        let scissor = gl.is_on(SCISSOR_TEST, viewports);
        let blend = gl.is_on(BLEND, true);
        let function = [
            BLEND_SRC_RGB,
            BLEND_DST_RGB,
            BLEND_SRC_ALPHA,
            BLEND_DST_ALPHA,
        ];
        let function = function.map(|name| gl.integer(name));
        let equation = [BLEND_EQUATION_RGB, BLEND_EQUATION_ALPHA].map(|name| gl.integer(name));
        let color_mask = gl.integers::<4>(COLOR_WRITEMASK);
        let polygon_mode = gl.integers::<2>(POLYGON_MODE);
        let lines = polygon_mode[0] != FILL || !matches!(polygon_mode[1], 0 | FILL);
        let viewport = gl.floats::<4>(VIEWPORT);
        let bind_vertex_array = gl.bind_vertex_array.filter(|_| self.vertex_array != 0);
        let vertex_array = bind_vertex_array.map_or(0, |_| gl.integer(VERTEX_ARRAY_BINDING) as u32);
        // On the unit that the game has active, so that there is one binding to put back.
        let unit = gl.integer(ACTIVE_TEXTURE) - TEXTURE0;
        let texture = gl.integer(TEXTURE_BINDING_2D) as u32;

        (gl.use_program)(self.program);
        // Refused while transform feedback runs.
        if !self.feedback && (gl.get_error)() != 0 {
            if framebuffer != 0 {
                gl.bind_draw_framebuffer(framebuffer);
            }
            return false;
        }
        if self.unit != unit {
            (gl.uniform1i)(self.picture, unit);
            self.unit = unit;
        }
        let mut room = UPLOAD_BYTES;
        for (image, slot) in images.iter().zip(&mut self.slots) {
            slot.update(gl, self.transfer, image.as_ref(), &mut room);
        }
        let other_buffer = !matches!(draw_buffer, BACK | BACK_LEFT);
        if other_buffer {
            (gl.draw_buffer)(BACK);
        }
        for (index, name) in self.switches.iter().enumerate() {
            if switched & (1 << index) != 0 {
                (gl.disable)(*name);
            }
        }
        if scissor {
            gl.switch(SCISSOR_TEST, false, viewports);
        }
        if let Some(under) = &mut self.under {
            let shown = self.slots.iter().filter_map(|slot| slot.place(window[1]));
            under.areas.clear();
            under
                .areas
                .extend(shown.map(|[x, y, width, height]| [x, y, x + width, y + height]));
            under.keep(gl, window);
        }
        if !blend {
            gl.switch(BLEND, true, true);
        }
        gl.set_blend([1, SRC_ALPHA_INVERSE as i32, 0, 1], [FUNC_ADD; 2]);
        gl.set_color_mask([1, 1, 1, 0]);
        if lines {
            gl.set_polygon_mode([FILL; 2]);
        }
        if let Some(bind) = bind_vertex_array {
            bind(self.vertex_array);
        }

        for slot in &self.slots {
            let Some(place) = slot.place(window[1]) else {
                continue;
            };
            let place = place.map(|value| value as f32);
            (gl.bind_texture)(TEXTURE_2D, slot.texture.name);
            gl.set_viewport(place);
            (gl.uniform4f)(self.place, place[0], place[1], place[2], place[3]);
            match gl.rect.filter(|_| self.vertex_array == 0) {
                Some(rect) => rect(-1, -1, 1, 1),
                None => (gl.draw_arrays)(TRIANGLE_STRIP, 0, 4),
            }
        }

        if let Some(bind) = bind_vertex_array {
            bind(vertex_array);
        }
        gl.set_viewport(viewport);
        if lines {
            gl.set_polygon_mode(polygon_mode);
        }
        gl.set_color_mask(color_mask);
        gl.set_blend(function, equation);
        if !blend {
            gl.switch(BLEND, false, true);
        }
        if scissor {
            gl.switch(SCISSOR_TEST, true, viewports);
        }
        for (index, name) in self.switches.iter().enumerate() {
            if switched & (1 << index) != 0 {
                (gl.enable)(*name);
            }
        }
        if other_buffer {
            (gl.draw_buffer)(draw_buffer);
        }
        if framebuffer != 0 {
            gl.bind_draw_framebuffer(framebuffer);
        }
        (gl.bind_texture)(TEXTURE_2D, texture);
        (gl.use_program)(program);
        true
    }

    unsafe fn uncover(&mut self) {
        let gl = &self.gl;
        let Some(under) = self.under.as_mut().filter(|under| !under.areas.is_empty()) else {
            return;
        };
        let read = gl.integer(READ_FRAMEBUFFER_BINDING) as u32;
        let framebuffer = gl.integer(DRAW_FRAMEBUFFER_BINDING) as u32;
        gl.bind_read_framebuffer(under.framebuffer);
        gl.bind_draw_framebuffer(0);
        let draw_buffer = gl.integer(DRAW_BUFFER) as u32;
        (gl.draw_buffer)(BACK);
        let viewports = gl.has_viewports();
        let scissor = gl.is_on(SCISSOR_TEST, viewports);
        if scissor {
            gl.switch(SCISSOR_TEST, false, viewports);
        }
        // NVIDIA can drop copies while the second one is on.
        let switches = [FRAMEBUFFER_SRGB, RASTERIZER_DISCARD];
        let switches = switches.map(|name| (name, (gl.is_enabled)(name) != 0));
        for (name, _) in switches.iter().filter(|(_, on)| *on) {
            (gl.disable)(*name);
        }
        for area in under.areas.drain(..) {
            gl.copy(area);
        }
        for (name, _) in switches.iter().filter(|(_, on)| *on) {
            (gl.enable)(*name);
        }
        if scissor {
            gl.switch(SCISSOR_TEST, true, viewports);
        }
        (gl.draw_buffer)(draw_buffer);
        gl.bind_draw_framebuffer(framebuffer);
        gl.bind_read_framebuffer(read);
    }
}

impl Under {
    /// Copies `areas` of the back buffer, which is bound for drawing. Changes the texture binding.
    unsafe fn keep(&mut self, gl: &Gl, size: [i32; 2]) {
        if self.areas.is_empty() {
            return;
        }
        if self.size != size {
            let buffer = gl.integer(PIXEL_UNPACK_BUFFER_BINDING) as u32;
            (gl.bind_buffer)(PIXEL_UNPACK_BUFFER, 0);
            if self.texture == 0 {
                self.texture = gl.new_texture();
            } else {
                (gl.bind_texture)(TEXTURE_2D, self.texture);
            }
            // Exact for every back buffer that is drawn on.
            let (kind, none) = (UNSIGNED_BYTE, std::ptr::null());
            (gl.tex_image)(TEXTURE_2D, 0, RGBA16, size[0], size[1], 0, BGRA, kind, none);
            (gl.bind_buffer)(PIXEL_UNPACK_BUFFER, buffer);
            if self.framebuffer == 0 {
                self.framebuffer = gl.new_framebuffer();
            }
            gl.bind_draw_framebuffer(self.framebuffer);
            if let Some(attach) = gl.framebuffer_texture {
                attach(
                    DRAW_FRAMEBUFFER,
                    COLOR_ATTACHMENT,
                    TEXTURE_2D,
                    self.texture,
                    0,
                );
            }
            self.size = size;
        }
        let read = gl.integer(READ_FRAMEBUFFER_BINDING) as u32;
        gl.bind_read_framebuffer(0);
        let read_buffer = gl.integer(READ_BUFFER) as u32;
        (gl.read_buffer)(BACK);
        gl.bind_draw_framebuffer(self.framebuffer);
        for area in &self.areas {
            gl.copy(*area);
        }
        gl.bind_draw_framebuffer(0);
        (gl.read_buffer)(read_buffer);
        gl.bind_read_framebuffer(read);
    }
}

/// The back buffer has the same content after a swap as before.
unsafe fn swap_copies(hdc: HDC) -> bool {
    let mut format = PIXELFORMATDESCRIPTOR::default();
    let size = size_of::<PIXELFORMATDESCRIPTOR>() as u32;
    DescribePixelFormat(hdc, GetPixelFormat(hdc), size, Some(&mut format)) != 0
        && format.dwFlags.contains(PFD_SWAP_COPY)
}

impl Slot {
    fn is_used(&self) -> bool {
        self.texture.name != 0 || self.next.name != 0
    }

    /// Has to be uploaded.
    fn needs(&self, image: Option<&super::Image<Pixels>>) -> bool {
        image.is_some_and(|image| {
            self.holds
                .is_none_or(|(number, _)| number != image.image.number)
        })
    }

    /// Left, bottom, width, height. Until the first picture is complete there is nothing.
    fn place(&self, window_height: i32) -> Option<[i32; 4]> {
        let (_, [x, y]) = self.holds?;
        let (width, height) = (self.texture.width as i32, self.texture.height as i32);
        Some([x, window_height - y - height, width, height])
    }

    /// Uploads what `room` allows. Changes the binding of the active texture unit.
    unsafe fn update(
        &mut self,
        gl: &Gl,
        transfer: bool,
        image: Option<&super::Image<Pixels>>,
        room: &mut u32,
    ) {
        let Some(image) = image else {
            // What comes back later starts anew.
            (self.holds, self.filling) = (None, None);
            return;
        };
        if let Some((number, place)) = &mut self.holds
            && *number == image.image.number
        {
            *place = [image.x, image.y];
            self.filling = None;
            return;
        }
        // One that was begun is completed first, so that quick changes cannot keep it from the screen.
        if self.filling.is_none() {
            self.filling = Some(image.clone());
            self.rows = 0;
        }
        let Some(filling) = &self.filling else {
            return;
        };
        let rows = (*room / (filling.width * 4)).min(filling.height - self.rows);
        if rows == 0 && *room < UPLOAD_BYTES {
            return;
        }
        // A row that is wider than all the room goes alone.
        let rows = rows.max(1);
        *room = room.saturating_sub(rows * filling.width * 4);
        upload(gl, transfer, &mut self.next, filling, self.rows, rows);
        self.rows += rows;
        if self.rows == filling.height {
            self.holds = Some((filling.image.number, [filling.x, filling.y]));
            self.filling = None;
            std::mem::swap(&mut self.texture, &mut self.next);
        }
    }
}

/// `rows` rows from `first` on. Leaves the texture bound.
unsafe fn upload(
    gl: &Gl,
    transfer: bool,
    texture: &mut Texture,
    image: &super::Image<Pixels>,
    first: u32,
    rows: u32,
) {
    let buffer = gl.integer(PIXEL_UNPACK_BUFFER_BINDING) as u32;
    if buffer != 0 {
        (gl.bind_buffer)(PIXEL_UNPACK_BUFFER, 0);
    }
    let unpack = UNPACK.map(|(name, _)| gl.integer(name));
    for ((name, packed), old) in UNPACK.into_iter().zip(unpack) {
        if old != packed {
            (gl.pixel_storei)(name, packed);
        }
    }
    let pixel_transfer = gl.pixel_transfer.filter(|_| transfer);
    let mut scales = [0.0; TRANSFER.len()];
    if let Some(set) = pixel_transfer {
        for ((name, plain), old) in TRANSFER.into_iter().zip(&mut scales) {
            [*old] = gl.floats::<1>(name);
            if *old != plain {
                set(name, plain);
            }
        }
    }

    if texture.name == 0 {
        texture.name = gl.new_texture();
        // One level: complete whatever filter a sampler object of the game asks for.
        (gl.tex_parameteri)(TEXTURE_2D, TEXTURE_MAX_LEVEL, 0);
        (gl.tex_parameteri)(TEXTURE_2D, TEXTURE_MIN_FILTER, NEAREST);
        (gl.tex_parameteri)(TEXTURE_2D, TEXTURE_MAG_FILTER, NEAREST);
    } else {
        (gl.bind_texture)(TEXTURE_2D, texture.name);
    }
    let (width, height) = (image.width as i32, image.height as i32);
    let kind = UNSIGNED_BYTE;
    if (texture.width, texture.height) != (image.width, image.height) {
        let none = std::ptr::null();
        (gl.tex_image)(TEXTURE_2D, 0, RGBA8, width, height, 0, BGRA, kind, none);
        (texture.width, texture.height) = (image.width, image.height);
    }
    let start = first as usize * image.width as usize * 4;
    // As long as the picture: `load` has checked its size.
    let pixels = image.image.bytes[start..].as_ptr().cast();
    let (first, rows) = (first as i32, rows as i32);
    (gl.tex_sub_image)(TEXTURE_2D, 0, 0, first, width, rows, BGRA, kind, pixels);

    if let Some(set) = pixel_transfer {
        for ((name, plain), old) in TRANSFER.into_iter().zip(scales) {
            if old != plain {
                set(name, old);
            }
        }
    }
    for ((name, packed), old) in UNPACK.into_iter().zip(unpack) {
        if old != packed {
            (gl.pixel_storei)(name, old);
        }
    }
    if buffer != 0 {
        (gl.bind_buffer)(PIXEL_UNPACK_BUFFER, buffer);
    }
}

unsafe fn link(gl: &Gl, version: (u32, u32)) -> Result<u32, u32> {
    let version = match version {
        (0..=2, _) => c"#version 120\n",
        (3, 0) => c"#version 130\n",
        _ => c"#version 140\n",
    };
    let program = (gl.create_program)();
    for (kind, source) in [(VERTEX_SHADER, VERTEX), (FRAGMENT_SHADER, FRAGMENT)] {
        let shader = (gl.create_shader)(kind);
        let parts = [version.as_ptr(), source.as_ptr()];
        (gl.shader_source)(shader, 2, parts.as_ptr(), std::ptr::null());
        (gl.compile_shader)(shader);
        (gl.attach_shader)(program, shader);
        // It goes with the program.
        (gl.delete_shader)(shader);
    }
    (gl.link_program)(program);
    let mut linked = 0;
    (gl.get_programiv)(program, LINK_STATUS, &mut linked);
    if linked == 0 {
        (gl.delete_program)(program);
        return Err(MISSING);
    }
    Ok(program)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn copies_are_used_again_but_never_while_shown() {
        unsafe {
            let copies = Copies::default();
            let shown = OpenGl::upload(&copies, 1, 1, &[1; 4]).unwrap();
            let next = OpenGl::upload(&copies, 1, 1, &[2; 4]).unwrap();
            assert_eq!((shown.bytes[0], next.bytes[0]), (1, 2));
            let place = shown.bytes.as_ptr();
            drop(shown);
            let third = OpenGl::upload(&copies, 1, 1, &[3; 4]).unwrap();
            assert!(third.bytes.as_ptr() == place && third != next);
            assert_eq!((next.bytes[0], copies.lock().unwrap().len()), (2, 2));
        }
    }
}
