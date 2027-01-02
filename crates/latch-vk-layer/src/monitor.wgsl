// The shaders of `monitor.rs`, with the light rules of latch-hook's `monitor.hlsl`. `monitor.spv` is this
// file as SPIR-V 1.0 (for Vulkan 1.0). After a change make it again, byte for byte the same for everyone,
// with a throwaway crate outside the workspace (e.g. in artifacts\) and the naga version of Cargo.lock:
//
//   [dependencies]
//   naga = { version = "=30.0.2", features = ["wgsl-in", "spv-out"] }
//   [workspace]
//
//   use naga::{back::spv, front::wgsl, valid};
//   fn main() {
//       let paths: Vec<String> = std::env::args().collect(); // monitor.wgsl monitor.spv
//       let module = wgsl::parse_str(&std::fs::read_to_string(&paths[1]).unwrap()).unwrap();
//       let info = valid::Validator::new(valid::ValidationFlags::all(), valid::Capabilities::IMMEDIATES)
//           .validate(&module).unwrap();
//       // No flags: no debug names, and Y stays as written here, downwards.
//       let options = spv::Options { lang_version: (1, 0), flags: spv::WriterFlags::empty(), ..Default::default() };
//       let words = spv::write_vec(&module, &info, &options, None).unwrap();
//       std::fs::write(&paths[2], words.iter().flat_map(|word| word.to_le_bytes()).collect::<Vec<u8>>()).unwrap();
//   }

struct Picture {
    // White of the picture in nits.
    white: f32,
    width: u32,
    height: u32,
}

var<immediate> picture: Picture;

// sRGB codes with premultiplied alpha, BGRA.
@group(0) @binding(0) var<storage, read> pixels: array<u32>;

struct Corner {
    @builtin(position) position: vec4<f32>,
    @location(0) texel: vec2<f32>,
}

// The viewport is the panel.
@vertex
fn vs(@builtin(vertex_index) id: u32) -> Corner {
    let corner = vec2<f32>(f32(id & 1u), f32(id >> 1u));
    var result: Corner;
    result.position = vec4<f32>(corner * 2.0 - 1.0, 0.0, 1.0);
    result.texel = corner * vec2<f32>(f32(picture.width), f32(picture.height));
    return result;
}

fn load(texel: vec2<f32>) -> vec4<f32> {
    // The GPU also runs this for pixels just outside the edges; see monitor.hlsl.
    let place = min(vec2<u32>(texel), vec2<u32>(picture.width, picture.height) - 1u);
    return unpack4x8unorm(pixels[place.y * picture.width + place.x]).bgra;
}

@fragment
fn ps(input: Corner) -> @location(0) vec4<f32> {
    return load(input.texel);
}

fn linear_light(code: vec3<f32>) -> vec3<f32> {
    let low = code / 12.92;
    let high = pow((code + 0.055) / 1.055, vec3<f32>(2.4));
    return select(high, low, code <= vec3<f32>(0.04045));
}

fn pq(nits: vec3<f32>) -> vec3<f32> {
    let p = pow(saturate(nits / 10000.0), vec3<f32>(0.1593017578125));
    return pow((0.8359375 + 18.8515625 * p) / (1.0 + 18.6875 * p), vec3<f32>(78.84375));
}

fn plain(color: vec4<f32>) -> vec3<f32> {
    return saturate(color.rgb / max(color.a, 1e-4));
}

fn cover(color: vec4<f32>, rest: f32) -> f32 {
    let code = plain(color);
    return mix(1.0 - rest, color.a, max(code.r, max(code.g, code.b)));
}

// Linear light, 1 = 80 nits; also for sRGB swapchains, which blend linear light.
@fragment
fn ps_scrgb(input: Corner) -> @location(0) vec4<f32> {
    let color = load(input.texel);
    let rest = linear_light(vec3<f32>(1.0 - color.a)).r;
    let alpha = cover(color, rest);
    return vec4<f32>(linear_light(plain(color)) * picture.white / 80.0 * alpha, alpha);
}

// PQ codes, BT.2020.
@fragment
fn ps_hdr10(input: Corner) -> @location(0) vec4<f32> {
    // By columns.
    let bt2020 = mat3x3<f32>(
        0.627404, 0.069097, 0.016391,
        0.329283, 0.919540, 0.088013,
        0.043313, 0.011362, 0.895595,
    );
    let color = load(input.texel);
    let rest = pq(picture.white * linear_light(vec3<f32>(1.0 - color.a))).r
        / pq(vec3<f32>(picture.white)).r;
    let alpha = cover(color, rest);
    return vec4<f32>(pq(bt2020 * linear_light(plain(color)) * picture.white) * alpha, alpha);
}
