//! Direct3D 11: device methods are free-threaded, so the render thread neither copies pixels nor
//! takes a keyed mutex or flushes. It draws within a device context state of its own.

use std::sync::atomic::{AtomicBool, Ordering};

use windows::Win32::Graphics::Direct3D::D3D11_PRIMITIVE_TOPOLOGY_TRIANGLESTRIP;
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BIND_CONSTANT_BUFFER, D3D11_BIND_SHADER_RESOURCE, D3D11_BLEND_DESC,
    D3D11_BLEND_INV_SRC_ALPHA, D3D11_BLEND_ONE, D3D11_BLEND_OP_ADD, D3D11_BLEND_ZERO,
    D3D11_BUFFER_DESC, D3D11_COLOR_WRITE_ENABLE_BLUE, D3D11_COLOR_WRITE_ENABLE_GREEN,
    D3D11_COLOR_WRITE_ENABLE_RED, D3D11_COMPARISON_ALWAYS, D3D11_CREATE_DEVICE_SINGLETHREADED,
    D3D11_CULL_NONE, D3D11_DEPTH_STENCIL_DESC, D3D11_DEPTH_STENCILOP_DESC, D3D11_FILL_SOLID,
    D3D11_RASTERIZER_DESC, D3D11_RENDER_TARGET_BLEND_DESC, D3D11_RENDER_TARGET_VIEW_DESC,
    D3D11_RTV_DIMENSION_TEXTURE2D, D3D11_RTV_DIMENSION_TEXTURE2DMS, D3D11_SDK_VERSION,
    D3D11_STENCIL_OP_KEEP, D3D11_SUBRESOURCE_DATA, D3D11_TEXTURE2D_DESC, D3D11_USAGE_IMMUTABLE,
    D3D11_VIEWPORT, ID3D11BlendState, ID3D11Buffer, ID3D11DepthStencilState, ID3D11Device,
    ID3D11Device1, ID3D11DeviceContext1, ID3D11PixelShader, ID3D11RasterizerState,
    ID3D11ShaderResourceView, ID3D11Texture2D, ID3D11VertexShader, ID3DDeviceContextState,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC,
};
use windows::core::Interface;

use super::{Coding, Painter, Render, Stage, code, view_format};

pub static STAGE: Stage<D3d11> = Stage::new();

pub struct D3d11;

pub struct Target {
    device: ID3D11Device,
    format: DXGI_FORMAT,
}

/// What stays the same between pictures on one device and target format.
pub struct Pipeline {
    device: ID3D11Device,
    light: ID3D11Buffer,
    vertex: ID3D11VertexShader,
    pixel: ID3D11PixelShader,
    blend: ID3D11BlendState,
    raster: ID3D11RasterizerState,
    depth: ID3D11DepthStencilState,
    state: ID3DDeviceContextState,
    /// What all images share is bound in `state`.
    bound: AtomicBool,
}

impl Painter for D3d11 {
    type Target = Target;
    type Pipeline = Pipeline;
    type Image = ID3D11ShaderResourceView;

    fn coding(target: &Target, white_nits: u32, hdr10: bool) -> Option<Coding> {
        Coding::new(target.format, white_nits, hdr10)
    }

    unsafe fn build(target: &Target, coding: Coding) -> Result<Pipeline, u32> {
        build(&target.device, coding)
    }

    unsafe fn upload(
        pipeline: &Pipeline,
        width: u32,
        height: u32,
        pixels: &[u8],
    ) -> Result<ID3D11ShaderResourceView, u32> {
        texture(&pipeline.device, width, height, pixels)
    }
}

unsafe fn texture(
    device: &ID3D11Device,
    width: u32,
    height: u32,
    pixels: &[u8],
) -> Result<ID3D11ShaderResourceView, u32> {
    let description = D3D11_TEXTURE2D_DESC {
        Width: width,
        Height: height,
        MipLevels: 1,
        ArraySize: 1,
        Format: DXGI_FORMAT_B8G8R8A8_UNORM,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Usage: D3D11_USAGE_IMMUTABLE,
        BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
        ..Default::default()
    };
    let data = D3D11_SUBRESOURCE_DATA {
        pSysMem: pixels.as_ptr().cast(),
        SysMemPitch: width * 4,
        SysMemSlicePitch: 0,
    };
    let (mut texture, mut view) = (None, None);
    device
        .CreateTexture2D(&description, Some(&data), Some(&mut texture))
        .map_err(code)?;
    let texture: ID3D11Texture2D = texture.ok_or(0xE000_0012u32)?;
    device
        .CreateShaderResourceView(&texture, None, Some(&mut view))
        .map_err(code)?;
    view.ok_or(0xE000_0012)
}

unsafe fn build(device: &ID3D11Device, coding: Coding) -> Result<Pipeline, u32> {
    if device.GetCreationFlags() & D3D11_CREATE_DEVICE_SINGLETHREADED.0 as u32 != 0 {
        return Err(0xE000_0013);
    }
    let (pixel, white): (&[u8], u32) = match coding {
        Coding::Srgb => (include_bytes!("d3d11_ps.cso"), 0),
        Coding::Scrgb(white) => (include_bytes!("d3d11_ps_scrgb.cso"), white),
        Coding::Hdr10(white) => (include_bytes!("d3d11_ps_hdr10.cso"), white),
    };
    let missing = || 0xE000_0012u32;
    let (mut vertex, mut pixel_shader) = (None, None);
    let (mut blend, mut raster, mut depth) = (None, None, None);
    device
        .CreateVertexShader(include_bytes!("d3d11_vs.cso"), None, Some(&mut vertex))
        .map_err(code)?;
    device
        .CreatePixelShader(pixel, None, Some(&mut pixel_shader))
        .map_err(code)?;
    let mut description = D3D11_BLEND_DESC::default();
    description.RenderTarget[0] = D3D11_RENDER_TARGET_BLEND_DESC {
        BlendEnable: true.into(),
        SrcBlend: D3D11_BLEND_ONE,
        DestBlend: D3D11_BLEND_INV_SRC_ALPHA,
        BlendOp: D3D11_BLEND_OP_ADD,
        SrcBlendAlpha: D3D11_BLEND_ZERO,
        DestBlendAlpha: D3D11_BLEND_ONE,
        BlendOpAlpha: D3D11_BLEND_OP_ADD,
        RenderTargetWriteMask: (D3D11_COLOR_WRITE_ENABLE_RED.0
            | D3D11_COLOR_WRITE_ENABLE_GREEN.0
            | D3D11_COLOR_WRITE_ENABLE_BLUE.0) as u8,
    };
    device
        .CreateBlendState(&description, Some(&mut blend))
        .map_err(code)?;
    device
        .CreateRasterizerState(
            &D3D11_RASTERIZER_DESC {
                FillMode: D3D11_FILL_SOLID,
                CullMode: D3D11_CULL_NONE,
                ..Default::default()
            },
            Some(&mut raster),
        )
        .map_err(code)?;
    let face = D3D11_DEPTH_STENCILOP_DESC {
        StencilFailOp: D3D11_STENCIL_OP_KEEP,
        StencilDepthFailOp: D3D11_STENCIL_OP_KEEP,
        StencilPassOp: D3D11_STENCIL_OP_KEEP,
        StencilFunc: D3D11_COMPARISON_ALWAYS,
    };
    let off = D3D11_DEPTH_STENCIL_DESC {
        DepthFunc: D3D11_COMPARISON_ALWAYS,
        FrontFace: face,
        BackFace: face,
        ..Default::default()
    };
    device
        .CreateDepthStencilState(&off, Some(&mut depth))
        .map_err(code)?;
    let constants = [white as f32, 0.0, 0.0, 0.0];
    let mut light = None;
    device
        .CreateBuffer(
            &D3D11_BUFFER_DESC {
                ByteWidth: size_of_val(&constants) as u32,
                Usage: D3D11_USAGE_IMMUTABLE,
                BindFlags: D3D11_BIND_CONSTANT_BUFFER.0 as u32,
                ..Default::default()
            },
            Some(&D3D11_SUBRESOURCE_DATA {
                pSysMem: constants.as_ptr().cast(),
                ..Default::default()
            }),
            Some(&mut light),
        )
        .map_err(code)?;
    let mut state = None;
    device
        .cast::<ID3D11Device1>()
        .map_err(code)?
        .CreateDeviceContextState(
            0,
            &[device.GetFeatureLevel()],
            D3D11_SDK_VERSION,
            &ID3D11Device1::IID,
            None,
            Some(&mut state),
        )
        .map_err(code)?;
    Ok(Pipeline {
        device: device.clone(),
        light: light.ok_or_else(missing)?,
        vertex: vertex.ok_or_else(missing)?,
        pixel: pixel_shader.ok_or_else(missing)?,
        blend: blend.ok_or_else(missing)?,
        raster: raster.ok_or_else(missing)?,
        depth: depth.ok_or_else(missing)?,
        state: state.ok_or_else(missing)?,
        bound: AtomicBool::new(false),
    })
}

pub unsafe fn draw(render: &mut Render<D3d11>, target: &ID3D11Texture2D) -> Result<bool, u32> {
    let mut description = D3D11_TEXTURE2D_DESC::default();
    target.GetDesc(&mut description);
    let device = target.GetDevice().map_err(code)?;
    let key = (device.as_raw() as u64, description.Format.0 as u32);
    let request = || Target {
        device: device.clone(),
        format: description.Format,
    };
    let Some(picture) = render.picture(&STAGE, key, request) else {
        return Ok(false);
    };
    let plain = view_format(description.Format).map(|format| D3D11_RENDER_TARGET_VIEW_DESC {
        Format: format,
        ViewDimension: if description.SampleDesc.Count > 1 {
            D3D11_RTV_DIMENSION_TEXTURE2DMS
        } else {
            D3D11_RTV_DIMENSION_TEXTURE2D
        },
        ..Default::default()
    });
    let plain = plain.as_ref().map(std::ptr::from_ref);
    let mut view = None;
    device
        .CreateRenderTargetView(target, plain, Some(&mut view))
        .map_err(code)?;
    let context: ID3D11DeviceContext1 = device
        .GetImmediateContext()
        .and_then(|context| context.cast())
        .map_err(code)?;
    let pipeline = &picture.pipeline;
    let mut game = None;
    context.SwapDeviceContextState(&pipeline.state, Some(&mut game));
    if !pipeline.bound.swap(true, Ordering::Relaxed) {
        context.IASetPrimitiveTopology(D3D11_PRIMITIVE_TOPOLOGY_TRIANGLESTRIP);
        context.VSSetShader(&pipeline.vertex, None);
        context.PSSetShader(&pipeline.pixel, None);
        context.PSSetConstantBuffers(0, Some(&[Some(pipeline.light.clone())]));
        context.OMSetBlendState(&pipeline.blend, None, u32::MAX);
        context.OMSetDepthStencilState(&pipeline.depth, 0);
        context.RSSetState(&pipeline.raster);
    }
    context.OMSetRenderTargets(Some(&[view]), None);
    for image in picture.images.iter().flatten() {
        let view = [Some(image.image.clone())];
        context.VSSetShaderResources(0, Some(&view));
        context.PSSetShaderResources(0, Some(&view));
        context.RSSetViewports(Some(&[D3D11_VIEWPORT {
            TopLeftX: image.x as f32,
            TopLeftY: image.y as f32,
            Width: image.width as f32,
            Height: image.height as f32,
            MinDepth: 0.0,
            MaxDepth: 1.0,
        }]));
        context.Draw(4, 0);
    }
    context.OMSetRenderTargets(None, None);
    if let Some(game) = game {
        context.SwapDeviceContextState(&game, None);
    }
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::monitor::{Images, MonitorHeader, MonitorPicture, Picture, load};
    use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_WARP;
    use windows::Win32::Graphics::Direct3D11::{
        D3D11_CPU_ACCESS_READ, D3D11_MAP_READ, D3D11_MAPPED_SUBRESOURCE, D3D11_USAGE_STAGING,
        D3D11CreateDeviceAndSwapChain,
    };
    use windows::Win32::Graphics::Dxgi::Common::{
        DXGI_FORMAT_R8G8B8A8_UNORM_SRGB, DXGI_FORMAT_R10G10B10A2_UNORM,
        DXGI_FORMAT_R16G16B16A16_FLOAT, DXGI_MODE_DESC,
    };
    use windows::Win32::Graphics::Dxgi::IDXGISwapChain;
    use windows::Win32::Graphics::Dxgi::{
        DXGI_SWAP_CHAIN_DESC, DXGI_SWAP_EFFECT_DISCARD, DXGI_SWAP_EFFECT_FLIP_DISCARD,
        DXGI_USAGE_RENDER_TARGET_OUTPUT,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, WINDOW_EX_STYLE, WS_OVERLAPPEDWINDOW,
    };
    use windows::core::w;

    const SIZE: u32 = 64;
    /// Black at 60 % and opaque white, in halves.
    const PANEL: [[u8; 4]; 2] = [[0, 0, 0, 153], [255; 4]];

    unsafe fn swapchain(
        format: DXGI_FORMAT,
        samples: u32,
        flip: bool,
    ) -> (IDXGISwapChain, ID3D11Device) {
        let window = CreateWindowExW(
            WINDOW_EX_STYLE::default(),
            w!("STATIC"),
            w!(""),
            WS_OVERLAPPEDWINDOW,
            0,
            0,
            64,
            64,
            None,
            None,
            None,
            None,
        )
        .unwrap();
        let description = DXGI_SWAP_CHAIN_DESC {
            BufferDesc: DXGI_MODE_DESC {
                Width: SIZE,
                Height: SIZE,
                Format: format,
                ..Default::default()
            },
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: samples,
                Quality: 0,
            },
            BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
            BufferCount: 2,
            OutputWindow: window,
            Windowed: true.into(),
            SwapEffect: if flip {
                DXGI_SWAP_EFFECT_FLIP_DISCARD
            } else {
                DXGI_SWAP_EFFECT_DISCARD
            },
            Flags: 0,
        };
        let (mut swapchain, mut device) = (None, None);
        D3D11CreateDeviceAndSwapChain(
            None,
            D3D_DRIVER_TYPE_WARP,
            Default::default(),
            Default::default(),
            None,
            D3D11_SDK_VERSION,
            Some(&description),
            Some(&mut swapchain),
            Some(&mut device),
            None,
            None,
        )
        .unwrap();
        (swapchain.unwrap(), device.unwrap())
    }

    /// One pixel of each half of the panel, over a game picture of `game` in the target's own units.
    unsafe fn drawn(
        format: DXGI_FORMAT,
        samples: u32,
        flip: bool,
        coding: Coding,
        game: f32,
    ) -> [[u8; 8]; 2] {
        let (swapchain, device) = swapchain(format, samples, flip);
        let context = device.GetImmediateContext().unwrap();
        let mut block = vec![0u64; (size_of::<MonitorHeader>() + (SIZE * SIZE * 4) as usize) / 8];
        let header = block.as_mut_ptr().cast::<MonitorHeader>();
        (*header).pictures[0] = MonitorPicture {
            visible: 1.into(),
            width: SIZE.into(),
            height: SIZE.into(),
            ..Default::default()
        };
        let pixels = header.add(1).cast::<[u8; 4]>();
        for index in 0..SIZE * SIZE {
            let half = index % SIZE / (SIZE / 2);
            pixels.add(index as usize).write(PANEL[half as usize]);
        }
        let pipeline = std::sync::Arc::new(build(&device, coding).unwrap());
        let upload = |width, height, pixels: &[u8]| texture(&device, width, height, pixels);
        let images = load(&*header, &Images::default(), &mut Vec::new(), upload)
            .unwrap()
            .unwrap();
        let picture = Some(Picture {
            key: (device.as_raw() as u64, format.0 as u32),
            pipeline,
            images,
            last_use: 0,
        });
        let buffer = swapchain.GetBuffer::<ID3D11Texture2D>(0).unwrap();
        let mut view = None;
        device
            .CreateRenderTargetView(&buffer, None, Some(&mut view))
            .unwrap();
        context.ClearRenderTargetView(view.as_ref().unwrap(), &[game, game, game, 1.0]);
        let mut render = Render {
            picture,
            retired: Vec::new(),
            requested: None,
            hidden: 0,
        };
        assert_eq!(draw(&mut render, &buffer), Ok(true));

        let mut description = D3D11_TEXTURE2D_DESC::default();
        buffer.GetDesc(&mut description);
        description.SampleDesc.Count = 1;
        let (mut single, mut staging) = (None, None);
        device
            .CreateTexture2D(&description, None, Some(&mut single))
            .unwrap();
        description.Usage = D3D11_USAGE_STAGING;
        description.BindFlags = 0;
        description.CPUAccessFlags = D3D11_CPU_ACCESS_READ.0 as u32;
        device
            .CreateTexture2D(&description, None, Some(&mut staging))
            .unwrap();
        let (single, staging) = (single.unwrap(), staging.unwrap());
        if samples > 1 {
            context.ResolveSubresource(&single, 0, &buffer, 0, format);
        } else {
            context.CopyResource(&single, &buffer);
        }
        context.CopyResource(&staging, &single);
        let mut data = D3D11_MAPPED_SUBRESOURCE::default();
        context
            .Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut data))
            .unwrap();
        let bytes = if format == DXGI_FORMAT_R16G16B16A16_FLOAT {
            8
        } else {
            4
        };
        [SIZE / 4, SIZE * 3 / 4].map(|x| {
            let mut pixel = [0; 8];
            let place = data.pData.cast::<u8>().add((x * bytes) as usize);
            std::ptr::copy_nonoverlapping(place, pixel.as_mut_ptr(), bytes as usize);
            pixel
        })
    }

    fn close(value: f32, expected: f32, tolerance: f32) {
        assert!((value - expected).abs() <= tolerance, "{value} {expected}");
    }

    /// 60 % black over mid-grey leaves 40 % of its code, whatever the target's format.
    #[test]
    fn panel_looks_the_same_on_sdr_targets() {
        let linear = ((0.5f32 + 0.055) / 1.055).powf(2.4);
        for (format, samples, flip, game) in [
            (DXGI_FORMAT_B8G8R8A8_UNORM, 1, false, 0.5),
            (DXGI_FORMAT_B8G8R8A8_UNORM, 1, true, 0.5),
            (DXGI_FORMAT_B8G8R8A8_UNORM, 4, false, 0.5),
            (DXGI_FORMAT_R8G8B8A8_UNORM_SRGB, 1, false, linear),
            (DXGI_FORMAT_R8G8B8A8_UNORM_SRGB, 4, false, linear),
        ] {
            let [black, white] = unsafe { drawn(format, samples, flip, Coding::Srgb, game) };
            close(black[1].into(), 255.0 * 0.5 * 0.4, 1.5);
            close(white[1].into(), 255.0, 0.0);
        }
    }

    #[test]
    fn panel_on_hdr_targets() {
        let half = |pixel: [u8; 8]| {
            let bits = u16::from_le_bytes([pixel[2], pixel[3]]);
            let exponent = i32::from(bits >> 10 & 31) - 15;
            (1.0 + f32::from(bits & 1023) / 1024.0) * 2f32.powi(exponent)
        };
        let nits = |pixel: [u8; 8]| {
            let bits = u32::from_le_bytes([pixel[0], pixel[1], pixel[2], pixel[3]]);
            latch_shared::tone::pq_to_nits((bits >> 10 & 1023) as f32 / 1023.0)
        };
        let rest = ((0.4f32 + 0.055) / 1.055).powf(2.4);
        unsafe {
            let format = DXGI_FORMAT_R16G16B16A16_FLOAT;
            let [black, white] = drawn(format, 1, true, Coding::Scrgb(240), 3.0);
            close(half(black), 3.0 * rest, 0.02);
            close(half(white), 3.0, 0.01);
            // 0.580689 is 203 nits.
            let format = DXGI_FORMAT_R10G10B10A2_UNORM;
            let [black, white] = drawn(format, 1, true, Coding::Hdr10(203), 0.580689);
            close(nits(black), 203.0 * rest, 1.0);
            close(nits(white), 203.0, 2.0);
        }
    }
}
