use std::cell::RefCell;
use std::collections::HashMap;
use std::mem::ManuallyDrop;
use std::ptr::null_mut;

use windows::Win32::Foundation::RECT;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::DXGI_RATIONAL;
use windows::core::{BOOL, Interface};

use crate::gpu::D3d11;

/// Where a picture of `input` size lies in one of `output` size: x, y, width, height, all even. It keeps
/// its shape, with bars at two sides; a difference that only rounding the output size made is ignored.
pub fn fit(input: (u32, u32), output: (u32, u32)) -> (u32, u32, u32, u32) {
    let scaled =
        |a: u32, b: u32, c: u32| (u64::from(a) * u64::from(b) / u64::from(c.max(1))) as u32;
    let full = (0, 0, output.0, output.1);
    let height = scaled(output.0, input.1, input.0);
    let (width, height) = if height <= output.1 {
        (output.0, height)
    } else {
        (scaled(output.1, input.0, input.1), output.1)
    };
    if output.0 - width <= 2 && output.1 - height <= 2 {
        return full;
    }
    let (width, height) = ((width & !1).max(2), (height & !1).max(2));
    (
        (output.0 - width) / 2 & !1,
        (output.1 - height) / 2 & !1,
        width,
        height,
    )
}

pub struct VideoConverter {
    device: ID3D11VideoDevice,
    context: ID3D11VideoContext,
    enumerator: ID3D11VideoProcessorEnumerator,
    processor: ID3D11VideoProcessor,
    input_views: RefCell<HashMap<usize, ID3D11VideoProcessorInputView>>,
    output_views: RefCell<HashMap<usize, ID3D11VideoProcessorOutputView>>,
}

impl VideoConverter {
    pub fn new(
        d3d: &D3d11,
        input_width: u32,
        input_height: u32,
        output_width: u32,
        output_height: u32,
        fps: u32,
    ) -> Result<Self, String> {
        let device = d3d
            .device
            .cast::<ID3D11VideoDevice>()
            .map_err(|error| error.to_string())?;
        let context = d3d
            .context
            .cast::<ID3D11VideoContext>()
            .map_err(|error| error.to_string())?;
        let rate = DXGI_RATIONAL {
            Numerator: fps,
            Denominator: 1,
        };
        let description = D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
            InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
            InputFrameRate: rate,
            InputWidth: input_width,
            InputHeight: input_height,
            OutputFrameRate: rate,
            OutputWidth: output_width,
            OutputHeight: output_height,
            Usage: D3D11_VIDEO_USAGE_PLAYBACK_NORMAL,
        };
        let enumerator = unsafe { device.CreateVideoProcessorEnumerator(&description) }
            .map_err(|error| error.to_string())?;
        let processor = unsafe { device.CreateVideoProcessor(&enumerator, 0) }
            .map_err(|error| error.to_string())?;
        unsafe {
            context.VideoProcessorSetStreamColorSpace(
                &processor,
                0,
                &D3D11_VIDEO_PROCESSOR_COLOR_SPACE::default(),
            );
            context.VideoProcessorSetOutputColorSpace(
                &processor,
                &D3D11_VIDEO_PROCESSOR_COLOR_SPACE {
                    _bitfield: (1 << 2) | (1 << 4),
                },
            );
            let output = (output_width, output_height);
            let (x, y, width, height) = fit((input_width, input_height), output);
            if (width, height) != output {
                // The background fills what the picture leaves of the output, in every frame. In the
                // output's own codes: NVIDIA does not limit the range of an RGB one.
                let black = D3D11_VIDEO_COLOR {
                    Anonymous: D3D11_VIDEO_COLOR_0 {
                        YCbCr: D3D11_VIDEO_COLOR_YCbCrA {
                            Y: 16.0 / 255.0,
                            Cb: 128.0 / 255.0,
                            Cr: 128.0 / 255.0,
                            A: 1.0,
                        },
                    },
                };
                context.VideoProcessorSetOutputBackgroundColor(&processor, true, &black);
                let place = RECT {
                    left: x as i32,
                    top: y as i32,
                    right: (x + width) as i32,
                    bottom: (y + height) as i32,
                };
                context.VideoProcessorSetStreamDestRect(&processor, 0, true, Some(&place));
            }
        }
        Ok(Self {
            device,
            context,
            enumerator,
            processor,
            input_views: RefCell::new(HashMap::new()),
            output_views: RefCell::new(HashMap::new()),
        })
    }

    pub fn convert(&self, input: &ID3D11Texture2D, output: &ID3D11Texture2D) -> Result<(), String> {
        let input_view = self.input_view(input)?;
        let output_view = self.output_view(output)?;
        let mut stream = D3D11_VIDEO_PROCESSOR_STREAM {
            Enable: BOOL(1),
            OutputIndex: 0,
            InputFrameOrField: 0,
            PastFrames: 0,
            FutureFrames: 0,
            ppPastSurfaces: null_mut(),
            pInputSurface: ManuallyDrop::new(Some(input_view)),
            ppFutureSurfaces: null_mut(),
            ppPastSurfacesRight: null_mut(),
            pInputSurfaceRight: ManuallyDrop::new(None),
            ppFutureSurfacesRight: null_mut(),
        };
        let result = unsafe {
            self.context.VideoProcessorBlt(
                &self.processor,
                &output_view,
                0,
                std::slice::from_ref(&stream),
            )
        };
        unsafe { ManuallyDrop::drop(&mut stream.pInputSurface) };
        result.map_err(|error| format!("VideoProcessorBlt failed: {error}"))
    }

    fn input_view(
        &self,
        texture: &ID3D11Texture2D,
    ) -> Result<ID3D11VideoProcessorInputView, String> {
        let key = texture.as_raw() as usize;
        if let Some(view) = self.input_views.borrow().get(&key).cloned() {
            return Ok(view);
        }
        let resource = texture
            .cast::<ID3D11Resource>()
            .map_err(|error| error.to_string())?;
        let description = D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
            FourCC: 0,
            ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
            Anonymous: D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0 {
                Texture2D: D3D11_TEX2D_VPIV {
                    MipSlice: 0,
                    ArraySlice: 0,
                },
            },
        };
        let mut view = None;
        unsafe {
            self.device.CreateVideoProcessorInputView(
                &resource,
                &self.enumerator,
                &description,
                Some(&mut view),
            )
        }
        .map_err(|error| format!("CreateVideoProcessorInputView failed: {error}"))?;
        let view = view.ok_or_else(|| "input view creation returned no view".to_owned())?;
        let mut views = self.input_views.borrow_mut();
        // One owned hook texture or the two WGC pool surfaces; recreation drops the whole cache.
        if views.len() == 3 {
            views.clear();
        }
        views.insert(key, view.clone());
        Ok(view)
    }

    fn output_view(
        &self,
        texture: &ID3D11Texture2D,
    ) -> Result<ID3D11VideoProcessorOutputView, String> {
        let key = texture.as_raw() as usize;
        if let Some(view) = self.output_views.borrow().get(&key).cloned() {
            return Ok(view);
        }
        let resource = texture
            .cast::<ID3D11Resource>()
            .map_err(|error| error.to_string())?;
        let description = D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
            ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D,
            Anonymous: D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0 {
                Texture2D: D3D11_TEX2D_VPOV { MipSlice: 0 },
            },
        };
        let mut view = None;
        unsafe {
            self.device.CreateVideoProcessorOutputView(
                &resource,
                &self.enumerator,
                &description,
                Some(&mut view),
            )
        }
        .map_err(|error| format!("CreateVideoProcessorOutputView failed: {error}"))?;
        let view = view.ok_or_else(|| "output view creation returned no view".to_owned())?;
        let mut views = self.output_views.borrow_mut();
        if views.len() == 4 {
            views.clear();
        }
        views.insert(key, view.clone());
        Ok(view)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hdr::texture;
    use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_NV12};

    #[test]
    fn another_shape_is_centred_and_the_same_one_fills_the_picture() {
        assert_eq!(fit((2560, 1440), (3840, 2160)), (0, 0, 3840, 2160));
        assert_eq!(fit((3440, 1440), (2560, 1440)), (0, 184, 2560, 1070));
        assert_eq!(fit((1080, 1920), (1920, 1080)), (656, 0, 606, 1080));
        assert_eq!(fit((1, 5000), (1920, 1080)), (958, 0, 2, 1080));
        // Sizes that rounding to even numbers made slightly different.
        for input in [(3840, 2115), (5120, 2161), (1367, 769), (101, 33)] {
            let output = crate::wgc::scaled_output_dimensions(input.0, input.1);
            assert_eq!(fit(input, output), (0, 0, output.0, output.1), "{input:?}");
        }
    }

    #[test]
    fn bars_are_black_whatever_the_output_held() {
        let d3d = D3d11::new_nvidia().unwrap();
        let (input_size, size) = ((256, 256), (512, 256));
        let grey = |level: u32| 0xff00_0000 | level * 0x01_01_01;
        let output = texture(&d3d.device, size, DXGI_FORMAT_NV12, false).unwrap();
        let blit = |from: (u32, u32), level: u32| {
            let input = texture(&d3d.device, from, DXGI_FORMAT_B8G8R8A8_UNORM, false).unwrap();
            let pixels = vec![grey(level); (from.0 * from.1) as usize];
            unsafe {
                d3d.context.UpdateSubresource(
                    &input,
                    0,
                    None,
                    pixels.as_ptr().cast(),
                    from.0 * 4,
                    0,
                )
            };
            VideoConverter::new(&d3d, from.0, from.1, size.0, size.1, 60)
                .unwrap()
                .convert(&input, &output)
                .unwrap();
        };
        blit(size, 255);
        blit(input_size, 128);
        let staging = texture(&d3d.device, size, DXGI_FORMAT_NV12, true).unwrap();
        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        let at = |mapped: &D3D11_MAPPED_SUBRESOURCE, x: usize, y: usize| unsafe {
            *mapped
                .pData
                .cast::<u8>()
                .add(y * mapped.RowPitch as usize + x)
        };
        unsafe {
            d3d.context.CopyResource(&staging, &output);
            d3d.context
                .Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
                .unwrap();
        }
        for y in [0, 100, 255] {
            for x in [0, 60, 125, 386, 511] {
                assert_eq!(at(&mapped, x, y), 16, "luma at {x},{y}");
            }
            assert!((at(&mapped, 256, y)).abs_diff(126) <= 2);
        }
        for x in [0, 1, 100, 101, 500, 501] {
            assert!(at(&mapped, x, 256 + 50).abs_diff(128) <= 1, "chroma at {x}");
        }
        unsafe { d3d.context.Unmap(&staging, 0) };
    }
}
