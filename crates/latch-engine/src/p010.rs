//! HDR10 pictures (R10G10B10A2, PQ, BT.2020) to the encoder's P010, scaled to its size: BT.2020 NCL
//! matrix, limited range, colour samples on the left. A shader writes the two planes, because NVIDIA's
//! video processor refuses this conversion and, asked anyway, stores the RGB codes without any matrix.

use windows::Win32::Graphics::Direct3D::D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT, DXGI_FORMAT_R16_UNORM, DXGI_FORMAT_R16G16_UNORM,
};
use windows::core::s;

use crate::convert::fit;
use crate::gpu::D3d11;
use crate::hdr::{bytes, compile};

// shortcut: one bilinear sample per pixel skips lines when scaling down to less than half; average more
// samples if encoders with such limits matter.
const SHADER: &str = r"
Texture2D<float4> source : register(t0);
SamplerState smooth : register(s0);

struct Corner { float4 position : SV_Position; float2 at : TEXCOORD; };

Corner vertex(uint id : SV_VertexID) {
    Corner corner;
    corner.at = float2((id << 1) & 2, id & 2);
    corner.position = float4(corner.at * float2(2, -2) + float2(-1, 1), 0, 1);
    return corner;
}

float luma(float3 color) { return dot(color, float3(0.2627, 0.6780, 0.0593)); }

// The 10 bits are the upper ones of 16.
float2 stored(float2 code) { return round(code) * 64 / 65535; }

float4 y_plane(Corner corner) : SV_Target {
    return stored(64 + 876 * luma(source.Sample(smooth, corner.at).rgb)).xxxx;
}

// A colour sample lies on the left one of its two columns, between its two rows. Two samples half a
// column to both sides weigh the columns around it 1:2:1.
float4 uv_plane(Corner corner) : SV_Target {
    float column = ddx(corner.at.x) / 2;
    float3 color = (source.Sample(smooth, corner.at).rgb
        + source.Sample(smooth, corner.at - float2(column, 0)).rgb) / 2;
    float y = luma(color);
    return stored(512 + 896 * float2((color.b - y) / 1.8814, (color.r - y) / 1.4746)).xyxy;
}
";

pub struct P010Converter {
    vertex: ID3D11VertexShader,
    planes: [ID3D11PixelShader; 2],
    sampler: ID3D11SamplerState,
    size: (u32, u32),
    /// By texture. A view holds its texture, so a pointer cannot come back as another one.
    inputs: Vec<(ID3D11Texture2D, ID3D11ShaderResourceView)>,
    outputs: Vec<(ID3D11Texture2D, [ID3D11RenderTargetView; 2])>,
}

impl P010Converter {
    /// `size` is that of the output; the input may have any and is fitted into it.
    pub fn new(d3d: &D3d11, size: (u32, u32)) -> Result<Self, String> {
        let shader = |entry| -> Result<ID3D11PixelShader, String> {
            let code = compile(SHADER, entry, s!("ps_5_0"))?;
            let mut shader = None;
            unsafe {
                d3d.device
                    .CreatePixelShader(bytes(&code), None, Some(&mut shader))
            }
            .map_err(|error| format!("P010 pass: {error}"))?;
            shader.ok_or_else(|| "P010 pass: nothing returned".into())
        };
        let planes = [shader(s!("y_plane"))?, shader(s!("uv_plane"))?];
        let code = compile(SHADER, s!("vertex"), s!("vs_5_0"))?;
        let description = D3D11_SAMPLER_DESC {
            Filter: D3D11_FILTER_MIN_MAG_LINEAR_MIP_POINT,
            AddressU: D3D11_TEXTURE_ADDRESS_CLAMP,
            AddressV: D3D11_TEXTURE_ADDRESS_CLAMP,
            AddressW: D3D11_TEXTURE_ADDRESS_CLAMP,
            ComparisonFunc: D3D11_COMPARISON_NEVER,
            ..Default::default()
        };
        let (mut vertex, mut sampler) = (None, None);
        unsafe {
            d3d.device
                .CreateVertexShader(bytes(&code), None, Some(&mut vertex))
                .and_then(|()| {
                    d3d.device
                        .CreateSamplerState(&description, Some(&mut sampler))
                })
        }
        .map_err(|error| format!("P010 pass: {error}"))?;
        let missing = "P010 pass: nothing returned";
        Ok(Self {
            vertex: vertex.ok_or(missing)?,
            planes,
            sampler: sampler.ok_or(missing)?,
            size,
            inputs: Vec::new(),
            outputs: Vec::new(),
        })
    }

    pub fn convert(
        &mut self,
        d3d: &D3d11,
        input: &ID3D11Texture2D,
        output: &ID3D11Texture2D,
    ) -> Result<(), String> {
        let view = self.input_view(&d3d.device, input)?;
        let targets = self.output_views(&d3d.device, output)?;
        let mut description = D3D11_TEXTURE2D_DESC::default();
        unsafe { input.GetDesc(&mut description) };
        let (x, y, width, height) = fit((description.Width, description.Height), self.size);
        let context = &d3d.context;
        unsafe {
            if (width, height) != self.size {
                for (target, code) in targets.iter().zip([64.0, 512.0]) {
                    context.ClearRenderTargetView(target, &[code * 64.0 / 65535.0; 4]);
                }
            }
            context.IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
            context.VSSetShader(&self.vertex, None);
            context.PSSetSamplers(0, Some(&[Some(self.sampler.clone())]));
            context.PSSetShaderResources(0, Some(&[Some(view)]));
            for ((shader, target), part) in self.planes.iter().zip(targets).zip([1, 2]) {
                context.PSSetShader(shader, None);
                context.RSSetViewports(Some(&[D3D11_VIEWPORT {
                    TopLeftX: (x / part) as f32,
                    TopLeftY: (y / part) as f32,
                    Width: (width / part) as f32,
                    Height: (height / part) as f32,
                    MaxDepth: 1.0,
                    ..Default::default()
                }]));
                context.OMSetRenderTargets(Some(&[Some(target)]), None);
                context.Draw(3, 0);
            }
            // The input is written next, the output read by the encoder.
            context.PSSetShaderResources(0, Some(&[None]));
            context.OMSetRenderTargets(None, None);
        }
        Ok(())
    }

    /// Lets go of the textures of a source that is no longer used.
    pub fn forget_inputs(&mut self) {
        self.inputs.clear();
    }

    fn input_view(
        &mut self,
        device: &ID3D11Device,
        input: &ID3D11Texture2D,
    ) -> Result<ID3D11ShaderResourceView, String> {
        if let Some((_, view)) = self.inputs.iter().find(|(texture, _)| texture == input) {
            return Ok(view.clone());
        }
        let mut view = None;
        unsafe { device.CreateShaderResourceView(input, None, Some(&mut view)) }
            .map_err(|error| format!("P010 input view: {error}"))?;
        let view = view.ok_or("P010 input view: none returned")?;
        // The game's picture and the one of the HDR pass.
        if self.inputs.len() == 2 {
            self.inputs.clear();
        }
        self.inputs.push((input.clone(), view.clone()));
        Ok(view)
    }

    fn output_views(
        &mut self,
        device: &ID3D11Device,
        output: &ID3D11Texture2D,
    ) -> Result<[ID3D11RenderTargetView; 2], String> {
        if let Some((_, views)) = self.outputs.iter().find(|(texture, _)| texture == output) {
            return Ok(views.clone());
        }
        // The format of the view selects the plane.
        let view = |format: DXGI_FORMAT| -> Result<ID3D11RenderTargetView, String> {
            let description = D3D11_RENDER_TARGET_VIEW_DESC {
                Format: format,
                ViewDimension: D3D11_RTV_DIMENSION_TEXTURE2D,
                Anonymous: D3D11_RENDER_TARGET_VIEW_DESC_0 {
                    Texture2D: D3D11_TEX2D_RTV { MipSlice: 0 },
                },
            };
            let mut view = None;
            unsafe { device.CreateRenderTargetView(output, Some(&description), Some(&mut view)) }
                .map_err(|error| format!("P010 output view: {error}"))?;
            view.ok_or_else(|| "P010 output view: none returned".into())
        };
        let views = [
            view(DXGI_FORMAT_R16_UNORM)?,
            view(DXGI_FORMAT_R16G16_UNORM)?,
        ];
        // The encoder's surfaces.
        if self.outputs.len() == 4 {
            self.outputs.clear();
        }
        self.outputs.push((output.clone(), views.clone()));
        Ok(views)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hdr::texture;
    use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_P010, DXGI_FORMAT_R10G10B10A2_UNORM};

    /// Y, Cb and Cr in 10 bits (BT.2020 NCL, limited range) of PQ codes in 10 bits.
    fn expected(color: [f32; 3]) -> [f32; 3] {
        let [r, g, b] = color.map(|code| code / 1023.0);
        let y = 0.2627 * r + 0.6780 * g + 0.0593 * b;
        [
            64.0 + 876.0 * y,
            512.0 + 896.0 * (b - y) / 1.8814,
            512.0 + 896.0 * (r - y) / 1.4746,
        ]
    }

    fn upload(
        d3d: &D3d11,
        (width, height): (u32, u32),
        color: impl Fn(u32, u32) -> [u32; 3],
    ) -> ID3D11Texture2D {
        let pixels: Vec<u32> = (0..width * height)
            .map(|at| {
                let [r, g, b] = color(at % width, at / width);
                r | g << 10 | b << 20 | 3 << 30
            })
            .collect();
        let format = DXGI_FORMAT_R10G10B10A2_UNORM;
        let input = texture(&d3d.device, (width, height), format, false).unwrap();
        unsafe {
            d3d.context
                .UpdateSubresource(&input, 0, None, pixels.as_ptr().cast(), width * 4, 0)
        };
        input
    }

    /// The 16-bit words of a converted picture, both planes without padding.
    fn convert(d3d: &D3d11, input: &ID3D11Texture2D, size: (u32, u32)) -> Vec<u16> {
        let output = texture(&d3d.device, size, DXGI_FORMAT_P010, false).unwrap();
        let mut converter = P010Converter::new(d3d, size).unwrap();
        converter.convert(d3d, input, &output).unwrap();
        let staging = texture(&d3d.device, size, DXGI_FORMAT_P010, true).unwrap();
        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        let mut words = Vec::new();
        unsafe {
            d3d.context.CopyResource(&staging, &output);
            d3d.context
                .Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
                .unwrap();
            for row in 0..(size.1 * 3 / 2) as usize {
                let line = mapped.pData.byte_add(row * mapped.RowPitch as usize);
                words.extend(std::slice::from_raw_parts(
                    line.cast::<u16>(),
                    size.0 as usize,
                ));
            }
            d3d.context.Unmap(&staging, 0);
        }
        assert!(words.iter().all(|word| word % 64 == 0));
        words
    }

    /// Y, Cb, Cr at a pixel.
    fn codes(words: &[u16], (width, height): (u32, u32), x: u32, y: u32) -> [f32; 3] {
        let chroma = (height + y / 2) * width + x / 2 * 2;
        [y * width + x, chroma, chroma + 1].map(|at| f32::from(words[at as usize] / 64))
    }

    #[test]
    fn hdr10_becomes_p010_with_the_right_codes() {
        let greys = [0, 4, 64, 200, 350, 448, 520, 594, 700, 769, 900, 1000, 1023];
        let mut colors: Vec<[u32; 3]> = greys.map(|code| [code; 3]).to_vec();
        for code in [300, 594, 769, 1023] {
            for mask in 1..7 {
                colors.push([1, 2, 4].map(|bit| if mask & bit == 0 { 0 } else { code }));
            }
        }
        colors.extend([[769, 520, 300], [300, 769, 594], [450, 350, 700]]);
        // One square per colour.
        const COLUMNS: u32 = 8;
        const SIDE: u32 = 64;
        let rows = (colors.len() as u32).div_ceil(COLUMNS);
        let (width, height) = (COLUMNS * SIDE, rows * SIDE);
        let d3d = D3d11::new_nvidia().unwrap();
        let input = upload(&d3d, (width, height), |x, y| {
            colors[(y / SIDE * COLUMNS + x / SIDE) as usize % colors.len()]
        });
        for size in [
            (width, height),
            (width / 2, height / 2),
            (width * 3 / 4, height * 3 / 4),
            (width * 2, height * 2),
        ] {
            let words = convert(&d3d, &input, size);
            let mut worst = [0f32; 3];
            for (square, &color) in (0u32..).zip(&colors) {
                let x = (square % COLUMNS * 2 + 1) * size.0 / (2 * COLUMNS);
                let y = (square / COLUMNS * 2 + 1) * size.1 / (2 * rows);
                let found = codes(&words, size, x, y);
                let wanted = expected(color.map(|code| code as f32));
                for ((worst, found), wanted) in worst.iter_mut().zip(found).zip(wanted) {
                    *worst = worst.max((found - wanted).abs());
                }
                assert!(
                    worst.iter().all(|error| *error <= 1.0),
                    "{size:?} {color:?}: {found:?}, not {wanted:?}"
                );
            }
            println!("{size:?}: largest errors in Y, Cb, Cr {worst:?} of 1023");
        }
    }

    #[test]
    fn another_shape_gets_black_bars() {
        let d3d = D3d11::new_nvidia().unwrap();
        let input = upload(&d3d, (128, 128), |_, _| [600, 600, 600]);
        let size = (256, 128);
        let words = convert(&d3d, &input, size);
        for y in [0, 64, 127] {
            for x in [0, 30, 61, 194, 255] {
                assert_eq!(codes(&words, size, x, y), [64.0, 512.0, 512.0], "{x},{y}");
            }
            for x in [66, 128, 189] {
                let found = codes(&words, size, x, y);
                assert!(
                    (found[0] - expected([600.0; 3])[0]).abs() <= 1.0,
                    "{found:?}"
                );
            }
        }
    }

    #[test]
    fn colour_samples_lie_on_the_left_column() {
        let d3d = D3d11::new_nvidia().unwrap();
        let (red, blue, size) = ([700, 100, 100], [100, 100, 700], (64, 64));
        // The column where blue starts, and its share in the samples of columns 32 and 34.
        for (edge, shares) in [(32, [0.75, 1.0]), (33, [0.25, 1.0]), (34, [0.0, 0.75])] {
            let input = upload(&d3d, size, |x, _| if x < edge { red } else { blue });
            let words = convert(&d3d, &input, size);
            for (x, share) in [32, 34].into_iter().zip(shares) {
                let mixed = [0, 1, 2].map(|channel| {
                    red[channel] as f32 * (1.0 - share) + blue[channel] as f32 * share
                });
                let (found, wanted) = (codes(&words, size, x, 20), expected(mixed));
                assert!(
                    (found[1] - wanted[1]).abs() <= 2.0 && (found[2] - wanted[2]).abs() <= 2.0,
                    "{edge} {x}: {found:?}, not {wanted:?}"
                );
            }
        }
    }

    #[test]
    #[ignore = "measurement"]
    fn measure() {
        let d3d = D3d11::new_nvidia().unwrap();
        for size in [(2560, 1440), (3840, 2160)] {
            let input = upload(&d3d, size, |x, y| [x % 1024, y % 1024, 500]);
            let output = texture(&d3d.device, size, DXGI_FORMAT_P010, false).unwrap();
            let staging = texture(&d3d.device, size, DXGI_FORMAT_P010, true).unwrap();
            let mut converter = P010Converter::new(&d3d, size).unwrap();
            let mut time = |passes| {
                let start = std::time::Instant::now();
                for _ in 0..passes {
                    converter.convert(&d3d, &input, &output).unwrap();
                }
                let cpu = start.elapsed();
                let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
                // Reading the output back waits for the passes before it.
                unsafe {
                    d3d.context.CopyResource(&staging, &output);
                    d3d.context
                        .Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
                        .unwrap();
                    d3d.context.Unmap(&staging, 0);
                }
                (cpu, start.elapsed())
            };
            time(1);
            let (_, base) = time(0);
            let (cpu, all) = time(1000);
            println!(
                "{size:?}: CPU {:?}, GPU {:?}",
                cpu / 1000,
                (all - base) / 1000
            );
        }
    }
}
