//! Frames as the session records them, in one pixel-shader pass before the video processor. SDR session:
//! HDR frames become SDR BGRA8, SDR frames pass through untouched. HDR session: everything becomes HDR10
//! (PQ, BT.2020, 10 bits), and HDR10 frames pass through untouched.

use std::sync::mpsc::{Receiver, RecvTimeoutError, sync_channel};
use std::time::{Duration, Instant};

use windows::Win32::Devices::Display::{
    DISPLAYCONFIG_DEVICE_INFO_GET_SDR_WHITE_LEVEL, DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME,
    DISPLAYCONFIG_DEVICE_INFO_HEADER, DISPLAYCONFIG_MODE_INFO, DISPLAYCONFIG_PATH_INFO,
    DISPLAYCONFIG_SDR_WHITE_LEVEL, DISPLAYCONFIG_SOURCE_DEVICE_NAME, DisplayConfigGetDeviceInfo,
    GetDisplayConfigBufferSizes, QDC_ONLY_ACTIVE_PATHS, QueryDisplayConfig,
};
use windows::Win32::Graphics::Direct3D::Fxc::{
    D3DCOMPILE_IEEE_STRICTNESS, D3DCOMPILE_OPTIMIZATION_LEVEL3, D3DCompile,
};
use windows::Win32::Graphics::Direct3D::{D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST, ID3DBlob};
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020, DXGI_FORMAT, DXGI_FORMAT_B8G8R8A8_UNORM,
    DXGI_FORMAT_R10G10B10A2_UNORM, DXGI_FORMAT_R16G16B16A16_FLOAT, DXGI_SAMPLE_DESC,
};
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory1, DXGI_RESOURCE_PRIORITY_MAXIMUM, IDXGIFactory1, IDXGIOutput6,
};
use windows::core::{Interface, PCSTR, s};

use latch_shared::tone::{BT2020_TO_BT709, GAME_KNEE, GAME_WHITE_NITS, PEAK_NITS, pq_to_nits};

use crate::gpu::D3d11;
use crate::targets::Source;

/// Linear 1.0 of scRGB.
const SCRGB_NITS: f32 = 80.0;
/// The brightest PQ code.
const PQ_NITS: f32 = 10000.0;
/// Linear BT.709 to linear BT.2020.
const BT709_TO_BT2020: [[f32; 3]; 3] = [
    [0.627404, 0.329283, 0.043313],
    [0.069097, 0.919540, 0.011362],
    [0.016391, 0.088013, 0.895595],
];
/// WGC frames may show ordinary SDR windows, which must stay practically exact.
const DESKTOP_KNEE: f32 = 0.9;

const ROWS: u32 = 32;
const RETRY: Duration = Duration::from_secs(2);
/// How often a hook capture with deep frames looks at its display.
const DISPLAY_CHECK: Duration = Duration::from_secs(2);
const FIRST_WAIT: Duration = Duration::from_secs(1);
const MAX_ATTEMPTS: u32 = 5;
/// Mean distances in stops: how far apart the two readings of a frame must be to try at all, and
/// how close the better one must come to what Windows shows.
const APART: f32 = 0.6;
const CLOSE: f32 = 0.4;

#[derive(Clone, Copy, PartialEq, Debug)]
pub struct Display {
    pub hdr: bool,
    /// Windows' "SDR content brightness"; 80 when the display is not in HDR.
    pub white_nits: f32,
    pub mastering: Mastering,
}

/// What an HDR file says about the display its pictures were made for: x and y of the primaries and of
/// white, and the brightness.
#[derive(Clone, Copy, PartialEq, Debug)]
pub struct Mastering {
    pub red: [f32; 2],
    pub green: [f32; 2],
    pub blue: [f32; 2],
    pub white: [f32; 2],
    pub min_nits: f32,
    pub max_nits: f32,
}

/// P3 primaries, 1000 nits: for displays that do not describe themselves.
const USUAL_DISPLAY: Mastering = Mastering {
    red: [0.680, 0.320],
    green: [0.265, 0.690],
    blue: [0.150, 0.060],
    white: [0.3127, 0.3290],
    min_nits: 0.0001,
    max_nits: 1000.0,
};

impl Mastering {
    fn or_usual(self) -> Self {
        let points = [self.red, self.green, self.blue, self.white];
        let plausible = points.as_flattened().iter().all(|c| *c > 0.0 && *c < 1.0)
            && (100.0..=PQ_NITS).contains(&self.max_nits)
            && (0.0..self.max_nits).contains(&self.min_nits);
        if plausible { self } else { USUAL_DISPLAY }
    }
}

const SDR_DISPLAY: Display = Display {
    hdr: false,
    white_nits: SCRGB_NITS,
    mastering: USUAL_DISPLAY,
};

fn forced() -> bool {
    std::env::var_os("LATCH_TEST_HDR").is_some()
}

/// The state of the display `source` is on. Errors mean "not HDR".
pub fn display_of(source: Source) -> Display {
    if forced() {
        return Display {
            hdr: true,
            white_nits: GAME_WHITE_NITS,
            mastering: USUAL_DISPLAY,
        };
    }
    let monitor = match source {
        Source::Window(window) => match crate::targets::display_of(window) {
            Source::Monitor(monitor) | Source::Window(monitor) => monitor,
        },
        Source::Monitor(monitor) => monitor,
    };
    match hdr_output(monitor) {
        Some((device, mastering)) => Display {
            hdr: true,
            white_nits: sdr_white(&device).unwrap_or(200.0),
            mastering,
        },
        None => SDR_DISPLAY,
    }
}

/// The GDI device name of the monitor's output and what the display can show, if it is in HDR.
fn hdr_output(monitor: isize) -> Option<([u16; 32], Mastering)> {
    // An existing factory keeps reporting the colour space it was created with.
    let factory: IDXGIFactory1 = unsafe { CreateDXGIFactory1() }.ok()?;
    let adapters = (0..).map_while(|index| unsafe { factory.EnumAdapters1(index) }.ok());
    for adapter in adapters {
        for output in (0..).map_while(|index| unsafe { adapter.EnumOutputs(index) }.ok()) {
            let Ok(output) = output.cast::<IDXGIOutput6>() else {
                continue;
            };
            let Ok(description) = (unsafe { output.GetDesc1() }) else {
                continue;
            };
            if description.Monitor.0 as isize == monitor {
                let mastering = Mastering {
                    red: description.RedPrimary,
                    green: description.GreenPrimary,
                    blue: description.BluePrimary,
                    white: description.WhitePoint,
                    min_nits: description.MinLuminance,
                    max_nits: description.MaxLuminance,
                };
                return (description.ColorSpace == DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020)
                    .then(|| (description.DeviceName, mastering.or_usual()));
            }
        }
    }
    None
}

fn sdr_white(device: &[u16; 32]) -> Option<f32> {
    let (mut path_count, mut mode_count) = (0, 0);
    unsafe { GetDisplayConfigBufferSizes(QDC_ONLY_ACTIVE_PATHS, &mut path_count, &mut mode_count) }
        .ok()
        .ok()?;
    let mut paths = vec![DISPLAYCONFIG_PATH_INFO::default(); path_count as usize];
    let mut modes = vec![DISPLAYCONFIG_MODE_INFO::default(); mode_count as usize];
    unsafe {
        QueryDisplayConfig(
            QDC_ONLY_ACTIVE_PATHS,
            &mut path_count,
            paths.as_mut_ptr(),
            &mut mode_count,
            modes.as_mut_ptr(),
            None,
        )
    }
    .ok()
    .ok()?;
    paths.truncate(path_count as usize);
    paths.iter().find_map(|path| {
        let mut name = DISPLAYCONFIG_SOURCE_DEVICE_NAME {
            header: DISPLAYCONFIG_DEVICE_INFO_HEADER {
                r#type: DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME,
                size: size_of::<DISPLAYCONFIG_SOURCE_DEVICE_NAME>() as u32,
                adapterId: path.sourceInfo.adapterId,
                id: path.sourceInfo.id,
            },
            ..Default::default()
        };
        // The packets start with their header, and the call fills the whole packet.
        let found = unsafe { DisplayConfigGetDeviceInfo((&raw mut name).cast()) } == 0;
        let text = |name: &[u16; 32]| name.iter().position(|&unit| unit == 0).unwrap_or(32);
        if !found
            || name.viewGdiDeviceName[..text(&name.viewGdiDeviceName)] != device[..text(device)]
        {
            return None;
        }
        let mut white = DISPLAYCONFIG_SDR_WHITE_LEVEL {
            header: DISPLAYCONFIG_DEVICE_INFO_HEADER {
                r#type: DISPLAYCONFIG_DEVICE_INFO_GET_SDR_WHITE_LEVEL,
                size: size_of::<DISPLAYCONFIG_SDR_WHITE_LEVEL>() as u32,
                adapterId: path.targetInfo.adapterId,
                id: path.targetInfo.id,
            },
            ..Default::default()
        };
        let found = unsafe { DisplayConfigGetDeviceInfo((&raw mut white).cast()) } == 0;
        (found && white.SDRWhiteLevel > 0).then(|| white.SDRWhiteLevel as f32 / 1000.0 * SCRGB_NITS)
    })
}

#[derive(Clone, Copy, PartialEq)]
pub enum Origin {
    Hook,
    Wgc,
}

/// What the pixels of a frame mean.
#[derive(Clone, Copy, PartialEq, Debug)]
enum Kind {
    /// sRGB codes in 8 or 10 bits.
    Sdr,
    /// Linear scRGB in FP16.
    Linear,
    /// PQ codes, BT.2020, 10 bits.
    Hdr10,
}

#[derive(Clone, Copy, PartialEq)]
enum Target {
    Sdr,
    Hdr10,
}

/// The constant buffer of both pixel shaders.
#[repr(C)]
#[derive(Clone, Copy, PartialEq)]
struct Mapping {
    /// Input units to multiples of reference white; to nits for HDR10 output.
    scale: f32,
    knee: f32,
    /// Brightest input in the curve's units; before `scale` for HDR10 output.
    top: f32,
    /// To SDR: the input is HDR10 instead of linear scRGB. To HDR10: it is sRGB codes instead.
    coded: u32,
}

impl Mapping {
    fn new(pq: bool, white_nits: f32, knee: f32) -> Self {
        let peak = (PEAK_NITS / white_nits).max(1.0);
        Self {
            scale: if pq { 1.0 } else { SCRGB_NITS } / white_nits,
            knee,
            top: (peak - knee) / (1.0 - knee),
            coded: pq.into(),
        }
    }

    /// scRGB to HDR10.
    const ABSOLUTE: Self = Self {
        scale: SCRGB_NITS,
        knee: 0.0,
        top: PQ_NITS / SCRGB_NITS,
        coded: 0,
    };

    /// To HDR10 from pictures for an SDR display, whose white (1.0) becomes that of HDR games.
    fn from_sdr(kind: Kind) -> Self {
        Self {
            scale: GAME_WHITE_NITS,
            knee: 0.0,
            top: 1.0,
            coded: (kind == Kind::Sdr).into(),
        }
    }

    /// Linear input for an SDR display: 1.0 is white, the rest clips as it does on screen.
    const CLIP: Self = Self {
        scale: 1.0,
        knee: 1.0,
        top: 1.0,
        coded: 0,
    };
}

const SHADER: &str = r"
Texture2D<float4> source : register(t0);
cbuffer Mapping : register(b0) { float scale; float knee; float top; uint coded; };

float4 vertex(uint id : SV_VertexID) : SV_Position {
    float2 corner = float2((id << 1) & 2, id & 2);
    return float4(corner * float2(2, -2) + float2(-1, 1), 0, 1);
}

float3 pq_to_nits(float3 code) {
    float3 p = pow(saturate(code), 1 / 78.84375);
    return 10000 * pow(max(p - 0.8359375, 0) / (18.8515625 - 18.6875 * p), 1 / 0.1593017578125);
}

float4 pixel(float4 position : SV_Position) : SV_Target {
    float3 color = source.Load(int3(position.xy, 0)).rgb;
    if (coded) {
        color = mul(BT2020_TO_BT709, pq_to_nits(color));
    }
    // max(NaN, 0) is 0; the upper bound keeps infinity out of the division.
    color = min(max(color, 0) * scale, 10000);
    float m = max(color.r, max(color.g, color.b));
    if (m > knee && knee < 1) {
        float t = (m - knee) / (1 - knee);
        color *= min(knee + (1 - knee) * t * (1 + t / (top * top)) / (1 + t), 1) / m;
    }
    color = saturate(color);
    return float4(color <= 0.0031308 ? color * 12.92 : 1.055 * pow(color, 1 / 2.4) - 0.055, 1);
}

float4 pixel_hdr10(float4 position : SV_Position) : SV_Target {
    float3 color = source.Load(int3(position.xy, 0)).rgb;
    if (coded) {
        color = color <= 0.04045 ? color / 12.92 : pow(max(color + 0.055, 0) / 1.055, 2.4);
    }
    // Negative parts of scRGB are colours outside BT.709, which BT.2020 has; an SDR display shows none.
    // NaN and negative infinity fail the comparison.
    color = color >= (top > 1 ? -top : 0) ? min(color, top) : 0;
    float3 y = pow(max(mul(BT709_TO_BT2020, color), 0) * scale / 10000, 0.1593017578125);
    return float4(pow((0.8359375 + 18.8515625 * y) / (1 + 18.6875 * y), 78.84375), 1);
}
";

fn shader_source() -> String {
    let matrix = |rows: [[f32; 3]; 3]| {
        let values: Vec<_> = rows.as_flattened().iter().map(f32::to_string).collect();
        format!("float3x3({})", values.join(", "))
    };
    SHADER
        .replace("BT2020_TO_BT709", &matrix(BT2020_TO_BT709))
        .replace("BT709_TO_BT2020", &matrix(BT709_TO_BT2020))
}

pub(crate) fn compile(source: &str, entry: PCSTR, target: PCSTR) -> Result<ID3DBlob, String> {
    let (mut code, mut messages) = (None, None);
    let result = unsafe {
        D3DCompile(
            source.as_ptr().cast(),
            source.len(),
            None,
            None,
            None,
            entry,
            target,
            // Without strictness the compiler may drop the NaN handling.
            D3DCOMPILE_OPTIMIZATION_LEVEL3 | D3DCOMPILE_IEEE_STRICTNESS,
            0,
            &mut code,
            Some(&mut messages),
        )
    };
    result.map_err(|error| {
        let text =
            messages.map(|blob: ID3DBlob| String::from_utf8_lossy(bytes(&blob)).into_owned());
        format!("HDR shader: {error} {}", text.unwrap_or_default())
    })?;
    code.ok_or_else(|| "HDR shader: no code".into())
}

pub(crate) fn bytes(blob: &ID3DBlob) -> &[u8] {
    unsafe { std::slice::from_raw_parts(blob.GetBufferPointer().cast(), blob.GetBufferSize()) }
}

pub(crate) fn texture(
    device: &ID3D11Device,
    (width, height): (u32, u32),
    format: DXGI_FORMAT,
    staging: bool,
) -> Result<ID3D11Texture2D, String> {
    let description = D3D11_TEXTURE2D_DESC {
        Width: width,
        Height: height,
        MipLevels: 1,
        ArraySize: 1,
        Format: format,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Usage: if staging {
            D3D11_USAGE_STAGING
        } else {
            D3D11_USAGE_DEFAULT
        },
        BindFlags: if staging {
            0
        } else {
            (D3D11_BIND_SHADER_RESOURCE.0 | D3D11_BIND_RENDER_TARGET.0) as u32
        },
        CPUAccessFlags: if staging {
            D3D11_CPU_ACCESS_READ.0 as u32
        } else {
            0
        },
        MiscFlags: 0,
    };
    let mut texture = None;
    unsafe { device.CreateTexture2D(&description, None, Some(&mut texture)) }
        .map_err(|error| format!("HDR texture: {error}"))?;
    texture.ok_or_else(|| "HDR texture: none returned".into())
}

/// The GPU objects of the pass, created with the first frame that needs it.
struct Mapper {
    vertex: ID3D11VertexShader,
    /// To SDR, to HDR10; compiled when first used.
    pixel: [Option<ID3D11PixelShader>; 2],
    constants: ID3D11Buffer,
    mapping: Option<Mapping>,
    output: Option<Output>,
    /// By texture. A view holds its texture, so a pointer cannot come back as another one.
    views: Vec<(ID3D11Texture2D, ID3D11ShaderResourceView)>,
}

struct Output {
    size: (u32, u32),
    target: Target,
    texture: ID3D11Texture2D,
    view: ID3D11RenderTargetView,
}

impl Mapper {
    fn new(device: &ID3D11Device) -> Result<Self, String> {
        let vertex_code = compile(&shader_source(), s!("vertex"), s!("vs_5_0"))?;
        let description = D3D11_BUFFER_DESC {
            ByteWidth: size_of::<Mapping>() as u32,
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: D3D11_BIND_CONSTANT_BUFFER.0 as u32,
            ..Default::default()
        };
        let (mut vertex, mut constants) = (None, None);
        unsafe {
            device
                .CreateVertexShader(bytes(&vertex_code), None, Some(&mut vertex))
                .and_then(|()| device.CreateBuffer(&description, None, Some(&mut constants)))
        }
        .map_err(|error| format!("HDR pass: {error}"))?;
        let missing = "HDR pass: nothing returned";
        Ok(Self {
            vertex: vertex.ok_or(missing)?,
            pixel: [None, None],
            constants: constants.ok_or(missing)?,
            mapping: None,
            output: None,
            views: Vec::new(),
        })
    }

    fn pixel(
        &mut self,
        device: &ID3D11Device,
        target: Target,
    ) -> Result<ID3D11PixelShader, String> {
        let (entry, known) = match target {
            Target::Sdr => (s!("pixel"), &mut self.pixel[0]),
            Target::Hdr10 => (s!("pixel_hdr10"), &mut self.pixel[1]),
        };
        if known.is_none() {
            let code = compile(&shader_source(), entry, s!("ps_5_0"))?;
            unsafe { device.CreatePixelShader(bytes(&code), None, Some(known)) }
                .map_err(|error| format!("HDR pass: {error}"))?;
        }
        known.clone().ok_or("HDR pass: nothing returned".into())
    }

    fn view(
        &mut self,
        device: &ID3D11Device,
        source: &ID3D11Texture2D,
    ) -> Result<ID3D11ShaderResourceView, String> {
        if let Some((_, view)) = self.views.iter().find(|(texture, _)| texture == source) {
            return Ok(view.clone());
        }
        let mut view = None;
        unsafe { device.CreateShaderResourceView(source, None, Some(&mut view)) }
            .map_err(|error| format!("HDR input view: {error}"))?;
        let view = view.ok_or("HDR input view: none returned")?;
        // One owned hook texture or the two WGC pool surfaces.
        if self.views.len() == 3 {
            self.views.clear();
        }
        self.views.push((source.clone(), view.clone()));
        Ok(view)
    }

    fn output(
        &mut self,
        device: &ID3D11Device,
        size: (u32, u32),
        target: Target,
    ) -> Result<(ID3D11Texture2D, ID3D11RenderTargetView), String> {
        if let Some(known) = &self.output
            && (known.size, known.target) == (size, target)
        {
            return Ok((known.texture.clone(), known.view.clone()));
        }
        let format = match target {
            Target::Sdr => DXGI_FORMAT_B8G8R8A8_UNORM,
            Target::Hdr10 => DXGI_FORMAT_R10G10B10A2_UNORM,
        };
        let texture = texture(device, size, format, false)?;
        // As for the hook's owned texture: a game filling the VRAM must not push it out.
        unsafe { texture.SetEvictionPriority(DXGI_RESOURCE_PRIORITY_MAXIMUM.0) };
        let mut view = None;
        unsafe { device.CreateRenderTargetView(&texture, None, Some(&mut view)) }
            .map_err(|error| format!("HDR output view: {error}"))?;
        let view = view.ok_or("HDR output view: none returned")?;
        self.output = Some(Output {
            size,
            target,
            texture: texture.clone(),
            view: view.clone(),
        });
        Ok((texture, view))
    }

    fn run(
        &mut self,
        d3d: &D3d11,
        source: &ID3D11Texture2D,
        size: (u32, u32),
        target: Target,
        mapping: Mapping,
    ) -> Result<ID3D11Texture2D, String> {
        let pixel = self.pixel(&d3d.device, target)?;
        let view = self.view(&d3d.device, source)?;
        let (texture, target) = self.output(&d3d.device, size, target)?;
        let context = &d3d.context;
        unsafe {
            if self.mapping != Some(mapping) {
                context.UpdateSubresource(
                    &self.constants,
                    0,
                    None,
                    (&raw const mapping).cast(),
                    0,
                    0,
                );
                self.mapping = Some(mapping);
            }
            context.IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
            context.VSSetShader(&self.vertex, None);
            context.PSSetShader(&pixel, None);
            context.PSSetConstantBuffers(0, Some(&[Some(self.constants.clone())]));
            context.PSSetShaderResources(0, Some(&[Some(view)]));
            context.RSSetViewports(Some(&[D3D11_VIEWPORT {
                Width: size.0 as f32,
                Height: size.1 as f32,
                MaxDepth: 1.0,
                ..Default::default()
            }]));
            context.OMSetRenderTargets(Some(&[Some(target)]), None);
            context.Draw(3, 0);
            // The input is written next by a copy or by WGC, the output read by the video processor.
            context.PSSetShaderResources(0, Some(&[None]));
            context.OMSetRenderTargets(None, None);
        }
        Ok(texture)
    }
}

/// Whether 10-bit frames are HDR10 or plain SDR. DXGI has no getter for a swapchain's colour space
/// and the hook comes too late to see it set, so the frame is read both ways and compared with what
/// Windows shows (WGC, whose FP16 frames have a known scale).
// shortcut: a game that switches its own HDR without changing size, format or the display's state is
// noticed only after re-arming; repeat the detection periodically if a game turns up that does.
struct Detection {
    pq: bool,
    done: bool,
    next: Instant,
    attempts: u32,
    answer: Option<Receiver<Result<Option<bool>, String>>>,
}

impl Detection {
    fn new(pq: bool) -> Self {
        Self {
            pq,
            done: false,
            next: Instant::now(),
            attempts: 0,
            answer: None,
        }
    }

    fn decide(&mut self, pq: bool, why: &str) {
        self.pq = pq;
        self.done = true;
        let name = if pq { "HDR10" } else { "SDR" };
        eprintln!("10-bit frames are {name} ({why})");
    }
}

/// Whether a session whose first frame has this format records in HDR. `pq`: whether 10-bit frames are
/// HDR10, `None` while that is not known (a dark picture); then the display's word counts.
fn records_hdr(display: Display, format: DXGI_FORMAT, pq: Option<bool>) -> bool {
    display.hdr
        && match format {
            DXGI_FORMAT_R16G16B16A16_FLOAT => true,
            DXGI_FORMAT_R10G10B10A2_UNORM => pq != Some(false),
            _ => false,
        }
}

/// Prepares one session's frames for the video processor.
pub struct Input {
    source: Source,
    origin: Origin,
    display: Display,
    checked: Instant,
    forced: bool,
    /// The session records HDR10.
    hdr: bool,
    seen: Option<(u32, u32, DXGI_FORMAT)>,
    detection: Detection,
    mapper: Option<Mapper>,
}

impl Input {
    pub fn new(source: Source, origin: Origin, display: Display) -> Self {
        Self {
            source,
            origin,
            display,
            checked: Instant::now(),
            forced: forced(),
            hdr: false,
            seen: None,
            detection: Detection::new(false),
            mapper: None,
        }
    }

    pub fn of_hook(&self) -> bool {
        self.origin == Origin::Hook
    }

    pub fn set_display(&mut self, display: Display) {
        self.display = display;
    }

    /// Whether to record in HDR if the user wants that, from the first frame. Windows' own capture has none
    /// yet, but its format follows the display. May wait for the comparison with the screen.
    pub fn suits_hdr(&mut self, d3d: &D3d11, first: Option<&ID3D11Texture2D>) -> bool {
        let Some(texture) = first else {
            return records_hdr(self.display, DXGI_FORMAT_R16G16B16A16_FLOAT, None);
        };
        self.look(d3d, texture);
        let format = self
            .seen
            .map_or(DXGI_FORMAT::default(), |(_, _, format)| format);
        let known = self.forced || self.detection.done;
        records_hdr(
            self.display,
            format,
            known.then_some(self.forced || self.detection.pq),
        )
    }

    /// Fixes the format of the session's frames; before the first `prepare`.
    // shortcut: a session that starts in SDR stays SDR when HDR is switched on later; restart the encoder and
    // the replay buffer then if users miss it.
    pub fn set_hdr(&mut self, hdr: bool) {
        self.hdr = hdr;
        // While it is not known what 10-bit frames are, they are what the session was started for.
        if hdr && !self.detection.done {
            self.detection.pq = true;
        }
    }

    /// What the display of an HDR session is like, for the file.
    pub fn mastering(&self) -> Option<Mastering> {
        self.hdr.then_some(self.display.mastering)
    }

    /// The frame in the session's format: itself or a converted copy (valid until the next call).
    pub fn prepare(
        &mut self,
        d3d: &D3d11,
        texture: &ID3D11Texture2D,
    ) -> Result<ID3D11Texture2D, String> {
        let kind = self.look(d3d, texture);
        if !self.hdr {
            return self.to_sdr(d3d, texture, kind);
        }
        let mapping = match kind {
            Kind::Hdr10 => return Ok(texture.clone()),
            Kind::Linear if self.display.hdr => Mapping::ABSOLUTE,
            Kind::Linear | Kind::Sdr => Mapping::from_sdr(kind),
        };
        self.map(d3d, texture, Target::Hdr10, mapping)
    }

    /// The SDR version of a frame that `prepare` has just had.
    pub fn screenshot(
        &mut self,
        d3d: &D3d11,
        texture: &ID3D11Texture2D,
    ) -> Result<ID3D11Texture2D, String> {
        let kind = self.look(d3d, texture);
        self.to_sdr(d3d, texture, kind)
    }

    fn to_sdr(
        &mut self,
        d3d: &D3d11,
        texture: &ID3D11Texture2D,
        kind: Kind,
    ) -> Result<ID3D11Texture2D, String> {
        let mapping = match kind {
            Kind::Sdr => return Ok(texture.clone()),
            Kind::Hdr10 => Mapping::new(true, GAME_WHITE_NITS, GAME_KNEE),
            Kind::Linear if !self.display.hdr => Mapping::CLIP,
            Kind::Linear if self.origin == Origin::Hook => {
                Mapping::new(false, GAME_WHITE_NITS, GAME_KNEE)
            }
            Kind::Linear => Mapping::new(false, self.display.white_nits, DESKTOP_KNEE),
        };
        self.map(d3d, texture, Target::Sdr, mapping)
    }

    fn map(
        &mut self,
        d3d: &D3d11,
        texture: &ID3D11Texture2D,
        target: Target,
        mapping: Mapping,
    ) -> Result<ID3D11Texture2D, String> {
        let mapper = match &mut self.mapper {
            Some(mapper) => mapper,
            None => {
                if !self.hdr {
                    eprintln!("HDR frames: mapping to SDR");
                }
                self.mapper.insert(Mapper::new(&d3d.device)?)
            }
        };
        let mut description = D3D11_TEXTURE2D_DESC::default();
        unsafe { texture.GetDesc(&mut description) };
        let size = (description.Width, description.Height);
        mapper.run(d3d, texture, size, target, mapping)
    }

    /// Whether the game's own frames are HDR10, as far as is known; `None` for Windows' capture.
    pub fn game_is_hdr10(&self) -> Option<bool> {
        let ten_bit = self
            .seen
            .is_some_and(|(_, _, format)| format == DXGI_FORMAT_R10G10B10A2_UNORM);
        (self.origin == Origin::Hook)
            .then(|| ten_bit && (self.forced || self.display.hdr && self.detection.pq))
    }

    /// What the frame is; keeps track of changes of the frames and of the display.
    fn look(&mut self, d3d: &D3d11, texture: &ID3D11Texture2D) -> Kind {
        let mut description = D3D11_TEXTURE2D_DESC::default();
        unsafe { texture.GetDesc(&mut description) };
        let (size, format) = ((description.Width, description.Height), description.Format);
        let deep = matches!(
            format,
            DXGI_FORMAT_R16G16B16A16_FLOAT | DXGI_FORMAT_R10G10B10A2_UNORM
        );
        let first = self.seen.is_none();
        let changed = !first && self.seen != Some((size.0, size.1, format));
        if first || changed {
            let same_format = self.seen.is_some_and(|(_, _, known)| known == format);
            self.detection = Detection::new(if same_format {
                self.detection.pq
            } else {
                self.hdr
            });
            self.seen = Some((size.0, size.1, format));
            if let Some(mapper) = &mut self.mapper {
                mapper.views.clear();
            }
        }
        if !deep {
            return Kind::Sdr;
        }
        // Windows may finish switching to HDR after the game's swapchain did, the user may switch it,
        // and windows move. The WGC session watches the display itself.
        if self.origin == Origin::Hook && (changed || self.checked.elapsed() >= DISPLAY_CHECK) {
            self.checked = Instant::now();
            let display = display_of(self.source);
            if display.hdr != self.display.hdr {
                self.detection = Detection::new(self.hdr || self.detection.pq);
            }
            self.display = display;
        }
        if format == DXGI_FORMAT_R16G16B16A16_FLOAT {
            Kind::Linear
        } else if self.is_pq(d3d, texture, first) {
            Kind::Hdr10
        } else {
            Kind::Sdr
        }
    }

    fn is_pq(&mut self, d3d: &D3d11, texture: &ID3D11Texture2D, first: bool) -> bool {
        if self.forced || self.origin == Origin::Wgc {
            return self.forced;
        }
        if self.detection.done {
            return self.detection.pq;
        }
        if self.detection.answer.is_none() && Instant::now() >= self.detection.next {
            self.ask(d3d, texture);
        }
        let detection = &mut self.detection;
        if let Some(answer) = &detection.answer {
            // Only the first frame waits, so that the replay starts in the right colours.
            let wait = if first { FIRST_WAIT } else { Duration::ZERO };
            let failure = match answer.recv_timeout(wait) {
                Ok(Ok(Some(pq))) => {
                    detection.decide(pq, "compared with the screen");
                    return pq;
                }
                Err(RecvTimeoutError::Timeout) => return detection.pq,
                Ok(Ok(None)) => "no clear match with the screen".to_owned(),
                Ok(Err(error)) => error,
                Err(RecvTimeoutError::Disconnected) => "the comparison failed".to_owned(),
            };
            detection.answer = None;
            detection.next = Instant::now() + RETRY;
            if detection.attempts >= MAX_ATTEMPTS {
                // An earlier answer for this format still beats none.
                detection.decide(detection.pq, &format!("assumed: {failure}"));
            }
        }
        detection.pq
    }

    /// Starts one comparison if this frame can answer the question.
    fn ask(&mut self, d3d: &D3d11, texture: &ID3D11Texture2D) {
        self.detection.next = Instant::now() + RETRY;
        if !self.display.hdr {
            return self.detection.decide(false, "the display is not in HDR");
        }
        let Ok(pixels) = sample(d3d, texture) else {
            return;
        };
        let [pq, sdr] = readings(&pixels, self.display.white_nits);
        if distance(&pq, &sdr) < APART {
            return;
        }
        let (sender, receiver) = sync_channel(1);
        let source = self.source;
        self.detection.attempts += 1;
        self.detection.answer = Some(receiver);
        std::thread::spawn(move || {
            let shown = crate::wgc::first_frame(source, true, sample);
            let _ = sender.send(shown.map(|pixels| {
                let nits = |pixel: &[f32; 3]| luma(*pixel, BT709) * SCRGB_NITS;
                closer(&pq, &sdr, &quantiles(pixels.iter().map(nits)))
            }));
        });
    }
}

const BT709: [f32; 3] = [0.2126, 0.7152, 0.0722];
const BT2020: [f32; 3] = [0.2627, 0.6780, 0.0593];

/// Quantiles of a frame's luminance in nits. Unlike averages or pixels in place, they survive
/// motion between two frames, window borders and different sizes.
type Quantiles = [f32; 19];

/// A 10-bit frame's luminance if it is HDR10, and if it is SDR shown at `white_nits`.
fn readings(pixels: &[[f32; 3]], white_nits: f32) -> [Quantiles; 2] {
    [
        quantiles(
            pixels
                .iter()
                .map(|pixel| luma(pixel.map(pq_to_nits), BT2020)),
        ),
        quantiles(
            pixels
                .iter()
                .map(|pixel| luma(pixel.map(srgb_to_linear), BT709) * white_nits),
        ),
    ]
}

fn luma(pixel: [f32; 3], weights: [f32; 3]) -> f32 {
    // Single channels may be negative (outside BT.709); the sum still is the luminance.
    let sum: f32 = pixel
        .iter()
        .zip(weights)
        .map(|(c, weight)| c * weight)
        .sum();
    sum.max(0.0)
}

fn srgb_to_linear(code: f32) -> f32 {
    if code <= 0.04045 {
        code / 12.92
    } else {
        ((code + 0.055) / 1.055).powf(2.4)
    }
}

fn quantiles(values: impl Iterator<Item = f32>) -> Quantiles {
    let mut values: Vec<f32> = values.collect();
    values.sort_unstable_by(f32::total_cmp);
    std::array::from_fn(|index| {
        values
            .get(values.len() * (index + 1) / 20)
            .copied()
            .unwrap_or(0.0)
    })
}

/// Mean difference in stops. The offset makes differences between near-blacks count for nothing. The
/// four largest are left out: the title bar in a window's WGC frame shifts the quantiles, which shows
/// where the picture has steep steps.
fn distance(a: &Quantiles, b: &Quantiles) -> f32 {
    let mut stops: Quantiles =
        std::array::from_fn(|index| ((a[index] + 0.5) / (b[index] + 0.5)).log2().abs());
    stops.sort_unstable_by(f32::total_cmp);
    let kept = &stops[..stops.len() - 4];
    kept.iter().sum::<f32>() / kept.len() as f32
}

/// Whether the screen shows the frame's HDR10 reading, or `None` if that is not clear.
fn closer(pq: &Quantiles, sdr: &Quantiles, shown: &Quantiles) -> Option<bool> {
    let (to_pq, to_sdr) = (distance(pq, shown), distance(sdr, shown));
    let (near, far) = (to_pq.min(to_sdr), to_pq.max(to_sdr));
    (near <= CLOSE && near * 2.0 < far).then_some(to_pq < to_sdr)
}

/// Pixels from evenly spaced rows: linear for FP16 frames, code values for 10-bit ones.
fn sample(d3d: &D3d11, frame: &ID3D11Texture2D) -> Result<Vec<[f32; 3]>, String> {
    let mut description = D3D11_TEXTURE2D_DESC::default();
    unsafe { frame.GetDesc(&mut description) };
    let (width, height, format) = (description.Width, description.Height, description.Format);
    let pixel_size = match format {
        DXGI_FORMAT_R16G16B16A16_FLOAT => 8,
        DXGI_FORMAT_R10G10B10A2_UNORM => 4,
        _ => return Err(format!("no HDR sampling of format {}", format.0)),
    };
    let staging = texture(&d3d.device, (width, ROWS), format, true)?;
    for row in 0..ROWS {
        let top = (2 * row + 1) * height / (2 * ROWS);
        let area = D3D11_BOX {
            left: 0,
            top,
            front: 0,
            right: width,
            bottom: top + 1,
            back: 1,
        };
        unsafe {
            d3d.context
                .CopySubresourceRegion(&staging, 0, 0, row, 0, frame, 0, Some(&area))
        };
    }
    let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
    unsafe {
        d3d.context
            .Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
    }
    .map_err(|error| format!("HDR sampling: {error}"))?;
    let step = (width / 128).max(1) as usize;
    let mut pixels = Vec::new();
    for row in 0..ROWS as usize {
        let line = unsafe {
            std::slice::from_raw_parts(
                mapped
                    .pData
                    .cast::<u8>()
                    .add(row * mapped.RowPitch as usize),
                width as usize * pixel_size,
            )
        };
        pixels.extend(line.chunks_exact(pixel_size).step_by(step).map(|pixel| {
            if pixel_size == 8 {
                [0, 2, 4].map(|at| half_to_f32(u16::from_le_bytes([pixel[at], pixel[at + 1]])))
            } else {
                let bits = u32::from_le_bytes([pixel[0], pixel[1], pixel[2], pixel[3]]);
                [0, 10, 20].map(|shift| (bits >> shift & 1023) as f32 / 1023.0)
            }
        }));
    }
    unsafe { d3d.context.Unmap(&staging, 0) };
    Ok(pixels)
}

/// IEEE half to float; infinity and NaN, which no real picture needs, become 0.
fn half_to_f32(half: u16) -> f32 {
    let (exponent, fraction) = (half >> 10 & 31, f32::from(half & 1023));
    let value = match exponent {
        0 => fraction * 2f32.powi(-24),
        31 => 0.0,
        _ => (1024.0 + fraction) * 2f32.powi(i32::from(exponent) - 25),
    };
    if half >> 15 == 1 { -value } else { value }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::Foundation::POINT;
    use windows::Win32::Graphics::Gdi::{MONITOR_DEFAULTTOPRIMARY, MonitorFromPoint};

    const HDR: Display = Display {
        hdr: true,
        white_nits: 240.0,
        mastering: USUAL_DISPLAY,
    };
    /// Never opened: tests that use it do not reach the comparison with the screen.
    const NOWHERE: Source = Source::Window(1);

    fn primary() -> Source {
        let monitor = unsafe { MonitorFromPoint(POINT::default(), MONITOR_DEFAULTTOPRIMARY) };
        Source::Monitor(monitor.0 as isize)
    }

    fn nits_to_pq(nits: f32) -> f32 {
        let y = (nits / 10000.0).powf(0.1593017578125);
        ((0.8359375 + 18.8515625 * y) / (1.0 + 18.6875 * y)).powf(78.84375)
    }

    fn linear_to_srgb8(value: f32) -> f32 {
        let value = value.clamp(0.0, 1.0);
        255.0
            * if value <= 0.0031308 {
                value * 12.92
            } else {
                1.055 * value.powf(1.0 / 2.4) - 0.055
            }
    }

    fn half(value: f32) -> u16 {
        if value.is_nan() {
            return 0x7e00;
        }
        let sign = u16::from(value.is_sign_negative()) << 15;
        let value = value.abs();
        if value.is_infinite() {
            return sign | 0x7c00;
        }
        if value < 2f32.powi(-14) {
            return sign | (value * 2f32.powi(24)).round() as u16;
        }
        // Rounding the fraction up may carry into the exponent, which is right.
        let bits = value.to_bits() + 0x1000;
        sign | (((bits >> 23) as u16 - 112) << 10 | (bits >> 13 & 1023) as u16)
    }

    /// One row per colour, 64 wide.
    fn upload(d3d: &D3d11, format: DXGI_FORMAT, colors: &[[f32; 3]]) -> ID3D11Texture2D {
        let result = texture(&d3d.device, (64, colors.len() as u32), format, false).unwrap();
        for (row, &[r, g, b]) in colors.iter().enumerate() {
            let pixel = match format {
                DXGI_FORMAT_R16G16B16A16_FLOAT => {
                    [r, g, b, 1.0].map(half).map(u16::to_le_bytes).concat()
                }
                DXGI_FORMAT_R10G10B10A2_UNORM => {
                    let [r, g, b] = [r, g, b].map(|code| (code * 1023.0).round() as u32);
                    (r | g << 10 | b << 20 | 3 << 30).to_le_bytes().to_vec()
                }
                _ => [b, g, r, 1.0].map(|code| (code * 255.0) as u8).to_vec(),
            };
            let line = pixel.repeat(64);
            let area = D3D11_BOX {
                left: 0,
                top: row as u32,
                front: 0,
                right: 64,
                bottom: row as u32 + 1,
                back: 1,
            };
            unsafe {
                d3d.context.UpdateSubresource(
                    &result,
                    0,
                    Some(&area),
                    line.as_ptr().cast(),
                    line.len() as u32,
                    0,
                )
            };
        }
        result
    }

    /// The first pixel of every row as RGB.
    fn read(d3d: &D3d11, frame: &ID3D11Texture2D) -> Vec<[u8; 3]> {
        let mut description = D3D11_TEXTURE2D_DESC::default();
        unsafe { frame.GetDesc(&mut description) };
        let (size, format) = ((description.Width, description.Height), description.Format);
        assert_eq!(format, DXGI_FORMAT_B8G8R8A8_UNORM);
        let staging = texture(&d3d.device, size, format, true).unwrap();
        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        unsafe {
            d3d.context.CopyResource(&staging, frame);
            d3d.context
                .Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
                .unwrap();
            let start = mapped.pData.cast::<[u8; 4]>();
            let rows = (0..size.1 as usize)
                .map(|row| start.byte_add(row * mapped.RowPitch as usize).read())
                .map(|[b, g, r, _]| [r, g, b])
                .collect();
            d3d.context.Unmap(&staging, 0);
            rows
        }
    }

    fn map(input: &mut Input, format: DXGI_FORMAT, colors: &[[f32; 3]]) -> Vec<[u8; 3]> {
        let d3d = D3d11::new_nvidia().unwrap();
        let mapped = input.prepare(&d3d, &upload(&d3d, format, colors)).unwrap();
        read(&d3d, &mapped)
    }

    fn hdr10(colors: &[[f32; 3]]) -> Vec<[u8; 3]> {
        let mut input = Input::new(NOWHERE, Origin::Hook, HDR);
        input.forced = true;
        map(&mut input, DXGI_FORMAT_R10G10B10A2_UNORM, colors)
    }

    fn assert_near(actual: u8, expected: f32) {
        assert!(
            (f32::from(actual) - expected).abs() <= 1.0,
            "{actual} instead of {expected}"
        );
    }

    #[test]
    fn pq_and_half_floats_decode_known_values() {
        for (code, nits) in [
            (0.5081, 100.0),
            (0.5806, 203.0),
            (0.7518, 1000.0),
            (1.0, 10000.0),
        ] {
            assert!((pq_to_nits(code) / nits - 1.0).abs() < 0.005, "{code}");
        }
        assert_eq!(pq_to_nits(0.0), 0.0);
        for value in [0.0, 1.0, -2.5, 0.000_01, 12.5, 65504.0] {
            assert!((half_to_f32(half(value)) - value).abs() <= value.abs() / 200.0);
        }
        assert_eq!(half_to_f32(half(f32::NAN)), 0.0);
        assert_eq!(half_to_f32(half(f32::INFINITY)), 0.0);
    }

    /// A made-up picture of code values: `level` plus variation, different for each `seed`.
    fn picture(level: f32, spread: f32, seed: u32) -> Vec<[f32; 3]> {
        let mut state = seed;
        let mut random = || {
            state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            (state >> 8) as f32 / (1 << 24) as f32 - 0.5
        };
        (0..4096)
            .map(|_| {
                let base = level + random() * spread;
                [(); 3].map(|()| (base + random() * 0.05).clamp(0.0, 1.0))
            })
            .collect()
    }

    #[test]
    fn detection_tells_hdr10_from_sdr_and_admits_doubt() {
        for (level, spread) in [(0.5, 0.4), (0.7, 0.3), (0.2, 0.15), (0.4, 0.8)] {
            let [pq, sdr] = readings(&picture(level, spread, 1), HDR.white_nits);
            assert!(distance(&pq, &sdr) >= APART, "{level}");
            // The screen shows a slightly later, brighter picture of the same scene.
            let [pq_later, sdr_later] = readings(&picture(level + 0.02, spread, 2), HDR.white_nits);
            assert_eq!(closer(&pq, &sdr, &pq_later), Some(true), "{level}");
            assert_eq!(closer(&pq, &sdr, &sdr_later), Some(false), "{level}");
            // Something else entirely (a loading screen came up in between).
            assert_eq!(closer(&pq, &sdr, &[5000.0; 19]), None, "{level}");
        }
        // Black, and the grey where both readings agree.
        for (level, spread) in [(0.0, 0.05), (0.35, 0.05)] {
            let [pq, sdr] = readings(&picture(level, spread, 1), HDR.white_nits);
            assert!(distance(&pq, &sdr) < APART, "{level}");
        }
        assert_eq!(quantiles(std::iter::empty()), [0.0; 19]);
    }

    #[test]
    fn a_title_bar_does_not_hide_the_answer() {
        // Three flat areas, and the same below a black bar of a tenth of the height.
        let codes = [0.5081, 0.5806, 0.7518];
        let frame: Vec<_> = (0..900).map(|index| [codes[index / 300]; 3]).collect();
        let [pq, sdr] = readings(&frame, 280.0);
        let shown = |nits: [f32; 3]| {
            quantiles((0..1000).map(|index| {
                if index < 100 {
                    0.0
                } else {
                    nits[(index - 100) / 300]
                }
            }))
        };
        assert_eq!(
            closer(&pq, &sdr, &shown([100.0, 203.0, 1000.0])),
            Some(true)
        );
        assert_eq!(closer(&pq, &sdr, &shown([62.0, 83.0, 147.0])), Some(false));
    }

    #[test]
    fn sdr_frames_pass_through() {
        let d3d = D3d11::new_nvidia().unwrap();
        let grey = [[0.5; 3]; 4];
        for (format, origin, display) in [
            (DXGI_FORMAT_B8G8R8A8_UNORM, Origin::Hook, HDR),
            (DXGI_FORMAT_R10G10B10A2_UNORM, Origin::Hook, SDR_DISPLAY),
            (DXGI_FORMAT_R10G10B10A2_UNORM, Origin::Wgc, HDR),
        ] {
            let frame = upload(&d3d, format, &grey);
            let mut input = Input::new(NOWHERE, origin, display);
            input.forced = false;
            assert_eq!(input.prepare(&d3d, &frame).unwrap(), frame);
            assert!(input.mapper.is_none());
        }
        // Too dark to tell: stays SDR without asking the screen, and will look again.
        let frame = upload(&d3d, DXGI_FORMAT_R10G10B10A2_UNORM, &[[0.01; 3]; 64]);
        let mut input = Input::new(NOWHERE, Origin::Hook, HDR);
        input.forced = false;
        assert_eq!(input.prepare(&d3d, &frame).unwrap(), frame);
        assert!(!input.detection.done && input.detection.attempts == 0);
    }

    #[test]
    fn a_failing_comparison_stays_sdr() {
        let d3d = D3d11::new_nvidia().unwrap();
        let frame = upload(&d3d, DXGI_FORMAT_R10G10B10A2_UNORM, &[[0.6; 3]; 64]);
        let mut input = Input::new(NOWHERE, Origin::Hook, HDR);
        input.forced = false;
        input.detection.attempts = MAX_ATTEMPTS - 1;
        input.seen = Some((64, 64, DXGI_FORMAT_R10G10B10A2_UNORM));
        assert!(!input.is_pq(&d3d, &frame, true));
        assert!(input.detection.done);
    }

    #[test]
    fn game_frames_keep_midtones_and_compress_highlights() {
        // Up to half of the reference white: exact.
        let dark: Vec<f32> = (0..=10).map(|step| step as f32 * 10.0).collect();
        let bright = [150.0, 203.0, 300.0, 400.0, 600.0, 800.0, 1000.0, 4000.0];
        let nits: Vec<f32> = dark.iter().copied().chain(bright).collect();
        let grey = |to: fn(f32) -> f32| nits.iter().map(|&n| [to(n); 3]).collect::<Vec<_>>();
        let mut input = Input::new(NOWHERE, Origin::Hook, HDR);
        let linear = map(
            &mut input,
            DXGI_FORMAT_R16G16B16A16_FLOAT,
            &grey(|nits| nits / SCRGB_NITS),
        );
        for result in [linear, hdr10(&grey(nits_to_pq))] {
            for (pixel, &nits) in result.iter().zip(&dark) {
                assert_near(pixel[1], linear_to_srgb8(nits / GAME_WHITE_NITS));
            }
            assert!(result.windows(2).all(|pair| pair[0][1] <= pair[1][1]));
            assert!(result[nits.len() - 3][1] < 255);
            assert!(result[nits.len() - 2][1] >= 254);
            assert_eq!(result[nits.len() - 1], [255; 3]);
        }
    }

    /// The first pixel of every row of an HDR session's frame, as PQ codes.
    fn read_hdr10(d3d: &D3d11, frame: &ID3D11Texture2D) -> Vec<[f32; 3]> {
        let mut description = D3D11_TEXTURE2D_DESC::default();
        unsafe { frame.GetDesc(&mut description) };
        let size = (description.Width, description.Height);
        assert_eq!(description.Format, DXGI_FORMAT_R10G10B10A2_UNORM);
        let staging = texture(&d3d.device, size, description.Format, true).unwrap();
        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        unsafe {
            d3d.context.CopyResource(&staging, frame);
            d3d.context
                .Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
                .unwrap();
            let rows = (0..size.1 as usize)
                .map(|row| {
                    let line = mapped.pData.byte_add(row * mapped.RowPitch as usize);
                    let bits = line.cast::<u32>().read();
                    [0, 10, 20].map(|shift| (bits >> shift & 1023) as f32 / 1023.0)
                })
                .collect();
            d3d.context.Unmap(&staging, 0);
            rows
        }
    }

    /// Frames of an HDR session as light in nits (BT.2020).
    fn hdr_session(display: Display, format: DXGI_FORMAT, colors: &[[f32; 3]]) -> Vec<[f32; 3]> {
        let d3d = D3d11::new_nvidia().unwrap();
        let mut input = Input::new(NOWHERE, Origin::Hook, display);
        input.forced = false;
        input.set_hdr(true);
        let frame = upload(&d3d, format, colors);
        if format == DXGI_FORMAT_R10G10B10A2_UNORM {
            input.look(&d3d, &frame);
            input.detection.decide(false, "test");
        }
        let codes = read_hdr10(&d3d, &input.prepare(&d3d, &frame).unwrap());
        codes.into_iter().map(|code| code.map(pq_to_nits)).collect()
    }

    fn to_bt2020(color: [f32; 3]) -> [f32; 3] {
        BT709_TO_BT2020.map(|row| row.iter().zip(color).map(|(factor, c)| factor * c).sum())
    }

    /// Within a rounding of the 10-bit PQ code.
    fn assert_light(found: [f32; 3], expected: [f32; 3]) {
        for (found, expected) in found.into_iter().zip(expected) {
            let codes = [found, expected].map(|nits| nits_to_pq(nits.max(0.0)) * 1023.0);
            assert!(
                (codes[0] - codes[1]).abs() <= 1.0,
                "{found} nits instead of {expected}"
            );
        }
    }

    const PATCHES: [[f32; 3]; 9] = [
        [0.0, 0.0, 0.0],
        [0.01, 0.01, 0.01],
        [0.2, 0.2, 0.2],
        [0.5, 0.5, 0.5],
        [1.0, 1.0, 1.0],
        [1.0, 0.0, 0.0],
        [0.0, 1.0, 0.0],
        [0.0, 0.0, 1.0],
        [0.8, 0.3, 0.1],
    ];

    #[test]
    fn an_hdr_session_keeps_the_light_of_scrgb() {
        let mut colors: Vec<_> = PATCHES.map(|color| color.map(|c| c * 12.5)).to_vec();
        colors.extend([[50.0; 3], [125.0; 3]]);
        // Pure BT.2020 green at 100 nits lies outside BT.709.
        colors.push([-0.587641, 1.132900, -0.100579].map(|c| c * 1.25));
        let format = DXGI_FORMAT_R16G16B16A16_FLOAT;
        let found = hdr_session(HDR, format, &colors);
        for (found, color) in found.iter().zip(&colors[..11]) {
            assert_light(*found, to_bt2020(*color).map(|c| c * SCRGB_NITS));
        }
        assert!(found.last().unwrap()[1] > 98.0 && found.last().unwrap()[0] < 0.1);

        let odd = [
            [f32::NAN, f32::NEG_INFINITY, 0.25],
            [f32::NAN; 3],
            [f32::INFINITY; 3],
            [-1.0; 3],
        ];
        let found = hdr_session(HDR, format, &odd);
        assert_light(
            found[0],
            to_bt2020([0.0, 0.0, 0.25]).map(|c| c * SCRGB_NITS),
        );
        assert_eq!(found[1], [0.0; 3]);
        assert_light(found[2], [PQ_NITS; 3]);
        assert_eq!(found[3], [0.0; 3]);
    }

    #[test]
    fn an_hdr_session_shows_sdr_pictures_with_white_at_203_nits() {
        for (format, steps) in [
            (DXGI_FORMAT_B8G8R8A8_UNORM, 255.0),
            (DXGI_FORMAT_R10G10B10A2_UNORM, 1023.0),
        ] {
            let codes = PATCHES.map(|color| color.map(|c| (c * steps).floor() / steps));
            // `upload` cuts off for 8 bits; half a step keeps it on the code.
            let sent = codes.map(|color| color.map(|c| c + 0.2 / steps));
            for (found, code) in hdr_session(HDR, format, &sent).into_iter().zip(codes) {
                assert_light(
                    found,
                    to_bt2020(code.map(srgb_to_linear)).map(|c| c * GAME_WHITE_NITS),
                );
            }
        }
        // FP16 after the display has left HDR: clipped as on screen.
        let colors = [[0.5; 3], [1.0; 3], [4.0; 3], [4.0, -1.0, 0.0]];
        let shown = [[0.5; 3], [1.0; 3], [1.0; 3], [1.0, 0.0, 0.0]];
        let found = hdr_session(SDR_DISPLAY, DXGI_FORMAT_R16G16B16A16_FLOAT, &colors);
        for (found, shown) in found.into_iter().zip(shown) {
            assert_light(found, to_bt2020(shown).map(|c| c * GAME_WHITE_NITS));
        }
    }

    #[test]
    fn an_hdr_session_passes_hdr10_through_and_its_screenshots_are_sdr() {
        let d3d = D3d11::new_nvidia().unwrap();
        // Too dark to compare with the screen: HDR10 is assumed.
        let dark = upload(&d3d, DXGI_FORMAT_R10G10B10A2_UNORM, &[[0.01; 3]; 64]);
        let mut input = Input::new(NOWHERE, Origin::Hook, HDR);
        input.forced = false;
        assert!(input.suits_hdr(&d3d, Some(&dark)));
        input.set_hdr(true);
        assert_eq!(input.prepare(&d3d, &dark).unwrap(), dark);
        assert!(input.mapper.is_none() && !input.detection.done);

        let colors = [[0.3; 3], [0.58; 3], [0.7, 0.5, 0.4]];
        let bright = upload(&d3d, DXGI_FORMAT_R10G10B10A2_UNORM, &colors);
        input.detection.decide(true, "test");
        input.seen = Some((64, 3, DXGI_FORMAT_R10G10B10A2_UNORM));
        assert_eq!(input.prepare(&d3d, &bright).unwrap(), bright);
        let picture = input.screenshot(&d3d, &bright).unwrap();
        assert_eq!(read(&d3d, &picture), hdr10(&colors));

        // The pass goes back and forth between the two outputs.
        let mut input = Input::new(NOWHERE, Origin::Hook, HDR);
        input.set_hdr(true);
        let linear = upload(&d3d, DXGI_FORMAT_R16G16B16A16_FLOAT, &[[0.5; 3]; 4]);
        for _ in 0..2 {
            let recorded = input.prepare(&d3d, &linear).unwrap();
            let picture = input.screenshot(&d3d, &linear).unwrap();
            assert_light(read_hdr10(&d3d, &recorded)[0].map(pq_to_nits), [40.0; 3]);
            assert_near(read(&d3d, &picture)[0][0], linear_to_srgb8(40.0 / 203.0));
        }
    }

    #[test]
    fn the_first_frame_decides_between_hdr_and_sdr() {
        let (fp16, ten, eight) = (
            DXGI_FORMAT_R16G16B16A16_FLOAT,
            DXGI_FORMAT_R10G10B10A2_UNORM,
            DXGI_FORMAT_B8G8R8A8_UNORM,
        );
        for (display, format, pq, expected) in [
            (HDR, fp16, None, true),
            (HDR, ten, Some(true), true),
            (HDR, ten, None, true),
            (HDR, ten, Some(false), false),
            (HDR, eight, None, false),
            (SDR_DISPLAY, fp16, None, false),
            (SDR_DISPLAY, ten, None, false),
            (SDR_DISPLAY, eight, None, false),
        ] {
            assert_eq!(
                records_hdr(display, format, pq),
                expected,
                "{format:?} {pq:?}"
            );
        }
        let d3d = D3d11::new_nvidia().unwrap();
        for (display, wgc) in [(HDR, true), (SDR_DISPLAY, false)] {
            let mut input = Input::new(NOWHERE, Origin::Wgc, display);
            assert_eq!(input.suits_hdr(&d3d, None), wgc);
        }
    }

    #[test]
    fn implausible_displays_are_replaced() {
        let real = Mastering {
            red: [0.68, 0.31],
            max_nits: 465.0,
            min_nits: 0.0,
            ..USUAL_DISPLAY
        };
        assert_eq!(real.or_usual(), real);
        for wrong in [
            Mastering {
                max_nits: 0.0,
                ..real
            },
            Mastering {
                max_nits: 20000.0,
                ..real
            },
            Mastering {
                max_nits: f32::NAN,
                ..real
            },
            Mastering {
                min_nits: -1.0,
                ..real
            },
            Mastering {
                white: [0.0; 2],
                ..real
            },
        ] {
            assert_eq!(wrong.or_usual(), USUAL_DISPLAY);
        }
    }

    /// The app shows HDR files with the same curve on the CPU.
    #[test]
    fn the_shader_and_the_shared_curve_agree() {
        let mut colors: Vec<_> = (0..=40).map(|step| [step as f32 / 40.0; 3]).collect();
        colors.extend(PATCHES.map(|color| color.map(|c| c * 0.75)));
        colors.extend(PATCHES.map(|color| color.map(|c| 0.3 + c * 0.3)));
        let colors: Vec<_> = colors
            .iter()
            .map(|color| color.map(|c| (c * 1023.0).round() / 1023.0))
            .collect();
        for (pixel, code) in hdr10(&colors).into_iter().zip(&colors) {
            let expected = latch_shared::tone::hdr10_to_srgb(*code);
            for (found, expected) in pixel.into_iter().zip(expected) {
                assert_near(found, expected * 255.0);
            }
        }
    }

    #[test]
    fn hdr10_colours_keep_their_hue() {
        // BT.709 red, green and blue at 50 and 400 nits, in BT.2020.
        let columns = [
            [0.627404, 0.069097, 0.016391],
            [0.329283, 0.919540, 0.088013],
            [0.043313, 0.011362, 0.895595],
        ];
        for (channel, column) in columns.into_iter().enumerate() {
            let colors = [50.0, 400.0].map(|nits| column.map(|part| nits_to_pq(part * nits)));
            let result = hdr10(&colors);
            assert_near(result[0][channel], linear_to_srgb8(50.0 / GAME_WHITE_NITS));
            assert!(result[1][channel] > 230);
            for pixel in result {
                for other in (0..3).filter(|&other| other != channel) {
                    // One 10-bit step of the strong channel is several 8-bit steps near black.
                    assert!(pixel[other] <= 14, "{pixel:?}");
                }
            }
        }
    }

    #[test]
    fn desktop_frames_keep_sdr_windows() {
        for white_nits in [80.0, 240.0, 480.0] {
            let display = Display { white_nits, ..HDR };
            let levels = [0.0, 0.02, 0.2, 0.5, 0.8, 0.89, 1.0];
            let colors = levels.map(|level| [level * white_nits / SCRGB_NITS; 3]);
            let mut input = Input::new(NOWHERE, Origin::Wgc, display);
            let result = map(&mut input, DXGI_FORMAT_R16G16B16A16_FLOAT, &colors);
            for (pixel, level) in result.iter().zip(levels).take(6) {
                assert_near(pixel[0], linear_to_srgb8(level));
            }
            assert!(result[6][0] >= 247, "{white_nits}: {:?}", result[6]);
        }
    }

    #[test]
    fn odd_values_are_safe_and_an_sdr_display_clips() {
        let colors = [
            [f32::NAN, -1.0, 0.25],
            [f32::NEG_INFINITY, f32::NAN, f32::NAN],
            [f32::INFINITY, 0.25, 0.0],
            [0.5, 1.0, 3.0],
        ];
        let mut input = Input::new(NOWHERE, Origin::Hook, SDR_DISPLAY);
        let result = map(&mut input, DXGI_FORMAT_R16G16B16A16_FLOAT, &colors);
        assert_eq!(result[0][..2], [0, 0]);
        assert_near(result[0][2], linear_to_srgb8(0.25));
        assert_eq!(result[1], [0; 3]);
        assert_eq!(result[2][0], 255);
        assert_near(result[3][0], linear_to_srgb8(0.5));
        assert_eq!(result[3][1..], [255, 255]);
        let mut input = Input::new(NOWHERE, Origin::Hook, HDR);
        let result = map(&mut input, DXGI_FORMAT_R16G16B16A16_FLOAT, &colors);
        assert_eq!(result[0][..2], [0, 0]);
        assert_eq!(result[1], [0; 3]);
        assert_eq!(result[2][0], 255);
    }

    #[test]
    fn size_changes_recreate_the_output() {
        let d3d = D3d11::new_nvidia().unwrap();
        let mut input = Input::new(NOWHERE, Origin::Wgc, HDR);
        let mut prepare = |rows| {
            let frame = upload(&d3d, DXGI_FORMAT_R16G16B16A16_FLOAT, &vec![[0.5; 3]; rows]);
            let mapped = input.prepare(&d3d, &frame).unwrap();
            assert_eq!(read(&d3d, &mapped).len(), rows);
            mapped
        };
        let first = prepare(8);
        for _ in 0..5 {
            assert_eq!(prepare(8), first);
        }
        assert_ne!(prepare(16), first);
    }

    #[test]
    fn the_primary_display_is_described() {
        let start = Instant::now();
        let display = display_of(primary());
        println!("{display:?} in {:?}", start.elapsed());
        assert!((SCRGB_NITS..=10000.0).contains(&display.white_nits));
        assert!(display.hdr || display == SDR_DISPLAY);
        assert_eq!(display_of(Source::Monitor(0)).hdr, forced());
    }

    /// Prints what the pass costs, and what a screen capture holds when the display is in HDR.
    #[test]
    #[ignore = "measurement"]
    fn measure() {
        let d3d = D3d11::new_nvidia().unwrap();
        for size in [(2560, 1440), (3840, 2160)] {
            let frame = texture(&d3d.device, size, DXGI_FORMAT_R16G16B16A16_FLOAT, false).unwrap();
            let mut input = Input::new(NOWHERE, Origin::Hook, HDR);
            let mapped = input.prepare(&d3d, &frame).unwrap();
            // Reading the output back waits for the passes before it.
            read(&d3d, &mapped);
            let time = |passes: u32, input: &mut Input| {
                let start = Instant::now();
                for _ in 0..passes {
                    input.prepare(&d3d, &frame).unwrap();
                }
                let cpu = start.elapsed();
                read(&d3d, &mapped);
                (cpu, start.elapsed())
            };
            let (_, base) = time(0, &mut input);
            let (cpu, all) = time(1000, &mut input);
            println!(
                "{size:?}: CPU {:?}, GPU {:?}",
                cpu / 1000,
                (all - base) / 1000
            );
            let start = Instant::now();
            sample(&d3d, &frame).unwrap();
            println!("{size:?}: sampling {:?}", start.elapsed());
        }
        let source = primary();
        let display = display_of(source);
        let start = Instant::now();
        let shown = crate::wgc::first_frame(source, true, sample).unwrap();
        println!("first FP16 frame after {:?}", start.elapsed());
        let shown = quantiles(shown.iter().map(|&pixel| luma(pixel, BT709) * SCRGB_NITS));
        println!("{display:?}, luminance on screen {shown:?}");
    }

    /// The screen's rows of pixels in linear light: scRGB, or decoded sRGB from an SDR capture.
    fn screen(source: Source, hdr: bool) -> ((u32, u32), Vec<[f32; 3]>) {
        crate::wgc::first_frame(source, hdr, |d3d, frame| {
            let mut description = D3D11_TEXTURE2D_DESC::default();
            unsafe { frame.GetDesc(&mut description) };
            let (size, format) = ((description.Width, description.Height), description.Format);
            let staging = texture(&d3d.device, size, format, true)?;
            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            let mut pixels = Vec::new();
            unsafe {
                d3d.context.CopyResource(&staging, frame);
                d3d.context
                    .Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
                    .unwrap();
                for row in 0..size.1 as usize {
                    let line = mapped.pData.byte_add(row * mapped.RowPitch as usize);
                    pixels.extend((0..size.0 as usize).map(|column| {
                        if format == DXGI_FORMAT_R16G16B16A16_FLOAT {
                            let [r, g, b, _] = line.cast::<[u16; 4]>().add(column).read();
                            [r, g, b].map(half_to_f32)
                        } else {
                            let [b, g, r, _] = line.cast::<[u8; 4]>().add(column).read();
                            [r, g, b].map(|code| srgb_to_linear(f32::from(code) / 255.0))
                        }
                    }));
                }
                d3d.context.Unmap(&staging, 0);
            }
            Ok((size, pixels))
        })
        .unwrap()
    }

    /// Plays the screen's own picture back as a game's 10-bit frame, in both encodings.
    #[test]
    #[ignore = "needs a display in HDR that shows something not too dark"]
    fn detection_against_the_real_screen() {
        let source = primary();
        let display = display_of(source);
        assert!(display.hdr);
        let (size, linear) = screen(source, true);
        let (_, sdr) = screen(source, false);
        let mut ratios: Vec<f32> = linear
            .iter()
            .zip(&sdr)
            .filter(|(_, sdr)| sdr[1] > 0.05)
            .map(|(linear, sdr)| linear[1] * SCRGB_NITS / sdr[1])
            .collect();
        ratios.sort_unstable_by(f32::total_cmp);
        let ratio = ratios.get(ratios.len() / 2);
        println!("SDR white on screen: {ratio:?} nits, Windows reports {display:?}");

        let to_pq = |pixel| to_bt2020(pixel).map(|part| nits_to_pq(part.max(0.0) * SCRGB_NITS));
        let as_pq: Vec<_> = linear.iter().map(|&pixel| to_pq(pixel)).collect();
        let as_sdr: Vec<_> = sdr
            .iter()
            .map(|pixel| pixel.map(|part| linear_to_srgb8(part) / 255.0))
            .collect();
        for (codes, expected) in [(as_pq, true), (as_sdr, false)] {
            let d3d = D3d11::new_nvidia().unwrap();
            let format = DXGI_FORMAT_R10G10B10A2_UNORM;
            let frame = texture(&d3d.device, size, format, false).unwrap();
            let data: Vec<u32> = codes
                .iter()
                .map(|code| {
                    let [r, g, b] = code.map(|part| (part * 1023.0).round() as u32);
                    r | g << 10 | b << 20 | 3 << 30
                })
                .collect();
            unsafe {
                d3d.context
                    .UpdateSubresource(&frame, 0, None, data.as_ptr().cast(), size.0 * 4, 0)
            };
            let [pq, sdr] = readings(&sample(&d3d, &frame).unwrap(), display.white_nits);
            println!("readings {} stops apart", distance(&pq, &sdr));
            let mut input = Input::new(source, Origin::Hook, display);
            let start = Instant::now();
            let mapped = input.prepare(&d3d, &frame).unwrap();
            println!("first frame took {:?}", start.elapsed());
            assert!(input.detection.done, "undecided");
            assert_eq!(mapped != frame, expected);
        }
    }
}
