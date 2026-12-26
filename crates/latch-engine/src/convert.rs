use std::cell::RefCell;
use std::collections::HashMap;
use std::mem::ManuallyDrop;
use std::ptr::null_mut;

use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::DXGI_RATIONAL;
use windows::core::{BOOL, Interface};

use crate::gpu::D3d11;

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
