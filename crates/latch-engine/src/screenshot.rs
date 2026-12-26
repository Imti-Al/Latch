//! Screenshots as PNG. While capturing, the next captured frame is read back once in the engine; the
//! game is not involved. Otherwise Windows.Graphics.Capture delivers a single frame of the source.

use std::path::Path;

use windows::Win32::Foundation::GENERIC_WRITE;
use windows::Win32::Graphics::Direct3D11::{
    D3D11_CPU_ACCESS_READ, D3D11_MAP_READ, D3D11_MAPPED_SUBRESOURCE, D3D11_TEXTURE2D_DESC,
    D3D11_USAGE_STAGING, ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT, DXGI_FORMAT_B8G8R8A8_TYPELESS, DXGI_FORMAT_B8G8R8A8_UNORM,
    DXGI_FORMAT_B8G8R8A8_UNORM_SRGB, DXGI_FORMAT_R8G8B8A8_TYPELESS, DXGI_FORMAT_R8G8B8A8_UNORM,
    DXGI_FORMAT_R8G8B8A8_UNORM_SRGB, DXGI_FORMAT_R10G10B10A2_UNORM, DXGI_SAMPLE_DESC,
};
use windows::Win32::Graphics::Imaging::{
    CLSID_WICImagingFactory, GUID_ContainerFormatPng, GUID_WICPixelFormat24bppBGR,
    IWICImagingFactory, WICBitmapEncoderNoCache,
};
use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance};
use windows::core::HSTRING;

use crate::hdr::{Input, Origin};
use crate::targets::Source;

/// One frame as it came from the GPU, rows without padding, 4 bytes per pixel.
pub struct Pixels {
    pub width: u32,
    pub height: u32,
    format: DXGI_FORMAT,
    data: Vec<u8>,
}

/// Runs on the thread that owns `context`; takes a few milliseconds at 4K.
pub fn read_back(
    device: &ID3D11Device,
    context: &ID3D11DeviceContext,
    texture: &ID3D11Texture2D,
) -> Result<Pixels, String> {
    let mut description = D3D11_TEXTURE2D_DESC::default();
    unsafe { texture.GetDesc(&mut description) };
    let staging_description = D3D11_TEXTURE2D_DESC {
        MipLevels: 1,
        ArraySize: 1,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Usage: D3D11_USAGE_STAGING,
        BindFlags: 0,
        CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
        MiscFlags: 0,
        ..description
    };
    let mut staging = None;
    unsafe { device.CreateTexture2D(&staging_description, None, Some(&mut staging)) }
        .map_err(|error| error.to_string())?;
    let staging = staging.ok_or("no staging texture")?;
    let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
    unsafe {
        context.CopyResource(&staging, texture);
        context
            .Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
            .map_err(|error| error.to_string())?;
    }
    let row_bytes = description.Width as usize * 4;
    let mut data = Vec::with_capacity(row_bytes * description.Height as usize);
    for row in 0..description.Height as usize {
        data.extend_from_slice(unsafe {
            std::slice::from_raw_parts(
                mapped
                    .pData
                    .cast::<u8>()
                    .add(row * mapped.RowPitch as usize),
                row_bytes,
            )
        });
    }
    unsafe { context.Unmap(&staging, 0) };
    Ok(Pixels {
        width: description.Width,
        height: description.Height,
        format: description.Format,
        data,
    })
}

/// A single frame of a window or display that no session captures.
pub fn capture_once(source: Source) -> Result<Pixels, String> {
    let display = crate::hdr::display_of(source);
    crate::wgc::first_frame(source, display.hdr, move |d3d, texture| {
        let texture = Input::new(source, Origin::Wgc, display).prepare(d3d, texture)?;
        read_back(&d3d.device, &d3d.context, &texture)
    })
}

fn to_bgr(pixels: &Pixels) -> Result<Vec<u8>, String> {
    let mut bgr = Vec::with_capacity(pixels.data.len() / 4 * 3);
    let source = pixels.data.chunks_exact(4);
    match pixels.format {
        DXGI_FORMAT_B8G8R8A8_UNORM
        | DXGI_FORMAT_B8G8R8A8_UNORM_SRGB
        | DXGI_FORMAT_B8G8R8A8_TYPELESS => source.for_each(|p| bgr.extend([p[0], p[1], p[2]])),
        DXGI_FORMAT_R8G8B8A8_UNORM
        | DXGI_FORMAT_R8G8B8A8_UNORM_SRGB
        | DXGI_FORMAT_R8G8B8A8_TYPELESS => source.for_each(|p| bgr.extend([p[2], p[1], p[0]])),
        DXGI_FORMAT_R10G10B10A2_UNORM => source.for_each(|p| {
            let value = u32::from_le_bytes([p[0], p[1], p[2], p[3]]);
            bgr.extend([22, 12, 2].map(|shift| (value >> shift) as u8));
        }),
        other => return Err(format!("unsupported picture format {}", other.0)),
    }
    Ok(bgr)
}

pub fn save_png(path: &Path, pixels: &Pixels) -> Result<(), String> {
    let bgr = to_bgr(pixels)?;
    if let Some(folder) = path.parent() {
        std::fs::create_dir_all(folder).map_err(|error| error.to_string())?;
    }
    let written = crate::audio::with_com(|| {
        (|| unsafe {
            let factory: IWICImagingFactory =
                CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER)?;
            let stream = factory.CreateStream()?;
            stream.InitializeFromFilename(&HSTRING::from(path.as_os_str()), GENERIC_WRITE.0)?;
            let encoder = factory.CreateEncoder(&GUID_ContainerFormatPng, std::ptr::null())?;
            encoder.Initialize(&stream, WICBitmapEncoderNoCache)?;
            let mut frame = None;
            encoder.CreateNewFrame(&mut frame, std::ptr::null_mut())?;
            let frame = frame.ok_or_else(windows::core::Error::from_thread)?;
            frame.Initialize(None)?;
            frame.SetSize(pixels.width, pixels.height)?;
            let mut format = GUID_WICPixelFormat24bppBGR;
            frame.SetPixelFormat(&mut format)?;
            frame.WritePixels(pixels.height, pixels.width * 3, &bgr)?;
            frame.Commit()?;
            encoder.Commit()
        })()
        .map_err(|error: windows::core::Error| error.to_string())
    });
    if written.is_err() {
        let _ = std::fs::remove_file(path);
    }
    written
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn game_formats_become_bgr() {
        let bgr = |format, data: [u8; 4]| {
            to_bgr(&Pixels {
                width: 1,
                height: 1,
                format,
                data: data.to_vec(),
            })
        };
        assert_eq!(
            bgr(DXGI_FORMAT_B8G8R8A8_UNORM, [1, 2, 3, 0]),
            Ok(vec![1, 2, 3])
        );
        assert_eq!(
            bgr(DXGI_FORMAT_R8G8B8A8_UNORM, [1, 2, 3, 0]),
            Ok(vec![3, 2, 1])
        );
        // Red at full scale in 10 bits.
        let red = 0x3ffu32.to_le_bytes();
        assert_eq!(bgr(DXGI_FORMAT_R10G10B10A2_UNORM, red), Ok(vec![0, 0, 255]));
        assert!(bgr(DXGI_FORMAT(10), [0; 4]).is_err());
    }
}
