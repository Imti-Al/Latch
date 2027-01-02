//! Direct3D 12: a command list of its own on the game's queue, with a fence for each. The pixels go
//! to video memory on the hook's thread through a copy queue.

use std::mem::ManuallyDrop;
use std::sync::Mutex;

use windows::Win32::Foundation::{CloseHandle, RECT, WAIT_OBJECT_0};
use windows::Win32::Graphics::Direct3D::D3D_PRIMITIVE_TOPOLOGY_TRIANGLESTRIP;
use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT, DXGI_SAMPLE_DESC};
use windows::Win32::Graphics::Dxgi::{DXGI_ERROR_DEVICE_REMOVED, IDXGISwapChain, IDXGISwapChain3};
use windows::Win32::System::Threading::{CreateEventW, WaitForSingleObject};
use windows::core::Interface;

use super::{Coding, Painter, Picture, Render, Stage, code, view_format};

pub static STAGE: Stage<D3d12> = Stage::new();

/// More than a game can have in flight, so that a busy one (a frame without the picture) is rare.
const FRAMES: usize = 8;
/// Longest wait for the GPU, never on a thread that presents.
const GPU_WAIT_MS: u32 = 500;

const VERTEX: &[u8] = include_bytes!("d3d12_vs.cso");

pub struct D3d12;

pub struct Target {
    device: ID3D12Device,
    format: DXGI_FORMAT,
}

pub struct Pipeline {
    device: ID3D12Device,
    white: f32,
    root: ID3D12RootSignature,
    state: ID3D12PipelineState,
    /// One descriptor: its content is read while the list is recorded.
    views: ID3D12DescriptorHeap,
    frames: Mutex<Frames>,
    copy: Mutex<Copy>,
}

struct Frames {
    uses: u64,
    frames: Vec<Frame>,
}

struct Frame {
    allocator: ID3D12CommandAllocator,
    list: ID3D12GraphicsCommandList,
    /// Its own, because the game may change the queue between frames.
    fence: ID3D12Fence,
    used: u64,
}

impl Frame {
    fn busy(&self) -> bool {
        unsafe { self.fence.GetCompletedValue() < self.used }
    }
}

struct Copy {
    queue: ID3D12CommandQueue,
    allocator: ID3D12CommandAllocator,
    list: ID3D12GraphicsCommandList,
    fence: ID3D12Fence,
    done: u64,
}

impl Painter for D3d12 {
    type Target = Target;
    type Pipeline = Pipeline;
    type Image = ID3D12Resource;

    fn coding(target: &Target, white_nits: u32, hdr10: bool) -> Option<Coding> {
        Coding::new(target.format, white_nits, hdr10)
    }

    unsafe fn build(target: &Target, coding: Coding) -> Result<Pipeline, u32> {
        build(target, coding).map_err(code)
    }

    unsafe fn upload(
        pipeline: &Pipeline,
        width: u32,
        height: u32,
        pixels: &[u8],
    ) -> Result<ID3D12Resource, u32> {
        debug_assert_eq!(pixels.len(), (width * height * 4) as usize);
        let mut copy = pipeline.copy.lock().map_err(|_| 0xE000_0012u32)?;
        upload(&pipeline.device, &mut copy, pixels)
    }

    fn idle(pipeline: &Pipeline, last_use: u64) -> bool {
        pipeline.frames.lock().is_ok_and(|frames| {
            let mut frames = frames.frames.iter();
            !frames.any(|frame| frame.used <= last_use && frame.busy())
        })
    }
}

unsafe fn build(target: &Target, coding: Coding) -> windows::core::Result<Pipeline> {
    let device = &target.device;
    let (pixel, white): (&[u8], u32) = match coding {
        Coding::Srgb => (include_bytes!("d3d12_ps.cso"), 0),
        Coding::Scrgb(white) => (include_bytes!("d3d12_ps_scrgb.cso"), white),
        Coding::Hdr10(white) => (include_bytes!("d3d12_ps_hdr10.cso"), white),
    };
    let shader = |bytes: &[u8]| D3D12_SHADER_BYTECODE {
        pShaderBytecode: bytes.as_ptr().cast(),
        BytecodeLength: bytes.len(),
    };
    let root: ID3D12RootSignature = device.CreateRootSignature(0, VERTEX)?;
    let mut description = D3D12_GRAPHICS_PIPELINE_STATE_DESC {
        // Borrowed: the description does not release it.
        pRootSignature: std::mem::transmute_copy(&root),
        VS: shader(VERTEX),
        PS: shader(pixel),
        SampleMask: u32::MAX,
        RasterizerState: D3D12_RASTERIZER_DESC {
            FillMode: D3D12_FILL_MODE_SOLID,
            CullMode: D3D12_CULL_MODE_NONE,
            ..Default::default()
        },
        PrimitiveTopologyType: D3D12_PRIMITIVE_TOPOLOGY_TYPE_TRIANGLE,
        NumRenderTargets: 1,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        ..Default::default()
    };
    description.RTVFormats[0] = view_format(target.format).unwrap_or(target.format);
    description.BlendState.RenderTarget[0] = D3D12_RENDER_TARGET_BLEND_DESC {
        BlendEnable: true.into(),
        SrcBlend: D3D12_BLEND_ONE,
        DestBlend: D3D12_BLEND_INV_SRC_ALPHA,
        BlendOp: D3D12_BLEND_OP_ADD,
        SrcBlendAlpha: D3D12_BLEND_ZERO,
        DestBlendAlpha: D3D12_BLEND_ONE,
        BlendOpAlpha: D3D12_BLEND_OP_ADD,
        RenderTargetWriteMask: (D3D12_COLOR_WRITE_ENABLE_RED.0
            | D3D12_COLOR_WRITE_ENABLE_GREEN.0
            | D3D12_COLOR_WRITE_ENABLE_BLUE.0) as u8,
        ..Default::default()
    };
    let state = device.CreateGraphicsPipelineState(&description)?;
    let mut frames = Vec::with_capacity(FRAMES);
    for _ in 0..FRAMES {
        let (allocator, list) = commands(device, D3D12_COMMAND_LIST_TYPE_DIRECT)?;
        frames.push(Frame {
            allocator,
            list,
            fence: device.CreateFence(0, D3D12_FENCE_FLAG_NONE)?,
            used: 0,
        });
    }
    let (allocator, list) = commands(device, D3D12_COMMAND_LIST_TYPE_COPY)?;
    Ok(Pipeline {
        device: device.clone(),
        white: white as f32,
        root,
        state,
        views: device.CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
            Type: D3D12_DESCRIPTOR_HEAP_TYPE_RTV,
            NumDescriptors: 1,
            ..Default::default()
        })?,
        frames: Mutex::new(Frames { uses: 0, frames }),
        copy: Mutex::new(Copy {
            queue: device.CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC {
                Type: D3D12_COMMAND_LIST_TYPE_COPY,
                ..Default::default()
            })?,
            allocator,
            list,
            fence: device.CreateFence(0, D3D12_FENCE_FLAG_NONE)?,
            done: 0,
        }),
    })
}

unsafe fn commands(
    device: &ID3D12Device,
    kind: D3D12_COMMAND_LIST_TYPE,
) -> windows::core::Result<(ID3D12CommandAllocator, ID3D12GraphicsCommandList)> {
    let allocator: ID3D12CommandAllocator = device.CreateCommandAllocator(kind)?;
    let list: ID3D12GraphicsCommandList = device.CreateCommandList(0, kind, &allocator, None)?;
    list.Close()?;
    Ok((allocator, list))
}

unsafe fn buffer(
    device: &ID3D12Device,
    heap: D3D12_HEAP_TYPE,
    state: D3D12_RESOURCE_STATES,
    bytes: usize,
) -> Result<ID3D12Resource, u32> {
    let mut buffer = None;
    device
        .CreateCommittedResource(
            &D3D12_HEAP_PROPERTIES {
                Type: heap,
                ..Default::default()
            },
            D3D12_HEAP_FLAG_NONE,
            &D3D12_RESOURCE_DESC {
                Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
                Width: bytes as u64,
                Height: 1,
                DepthOrArraySize: 1,
                MipLevels: 1,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
                ..Default::default()
            },
            state,
            None,
            &mut buffer,
        )
        .map_err(code)?;
    buffer.ok_or(0xE000_0012)
}

/// Buffers fall back to the common state after a copy queue and are readable in a shader from there,
/// so the drawing needs no barrier for them.
unsafe fn upload(
    device: &ID3D12Device,
    copy: &mut Copy,
    pixels: &[u8],
) -> Result<ID3D12Resource, u32> {
    // The last copy did not end in time.
    if copy.fence.GetCompletedValue() < copy.done {
        return Err(0xE000_0016);
    }
    let bytes = pixels.len();
    let staging = buffer(
        device,
        D3D12_HEAP_TYPE_UPLOAD,
        D3D12_RESOURCE_STATE_GENERIC_READ,
        bytes,
    )?;
    let image = buffer(
        device,
        D3D12_HEAP_TYPE_DEFAULT,
        D3D12_RESOURCE_STATE_COMMON,
        bytes,
    )?;
    let mut place = std::ptr::null_mut();
    let unread = D3D12_RANGE { Begin: 0, End: 0 };
    staging
        .Map(0, Some(&unread), Some(&mut place))
        .map_err(code)?;
    std::ptr::copy_nonoverlapping(pixels.as_ptr(), place.cast(), bytes);
    staging.Unmap(0, None);
    copy.allocator.Reset().map_err(code)?;
    copy.list.Reset(&copy.allocator, None).map_err(code)?;
    copy.list
        .CopyBufferRegion(&image, 0, &staging, 0, bytes as u64);
    copy.list.Close().map_err(code)?;
    let list = copy.list.cast::<ID3D12CommandList>().map_err(code)?;
    copy.queue.ExecuteCommandLists(&[Some(list)]);
    copy.done += 1;
    let done = copy.queue.Signal(&copy.fence, copy.done).map_err(code);
    if done.is_err() || !wait(&copy.fence, copy.done) {
        // The GPU may still use them.
        std::mem::forget((staging, image));
        return Err(done.err().unwrap_or(0xE000_0016));
    }
    Ok(image)
}

unsafe fn wait(fence: &ID3D12Fence, value: u64) -> bool {
    if fence.GetCompletedValue() >= value {
        return true;
    }
    let Ok(event) = CreateEventW(None, false, false, None) else {
        return false;
    };
    let done = fence.SetEventOnCompletion(value, event).is_ok()
        && WaitForSingleObject(event, GPU_WAIT_MS) == WAIT_OBJECT_0;
    let _ = CloseHandle(event);
    done
}

/// The game resizes its swapchain: nothing of ours may still use the old back buffers.
pub(crate) fn before_resize() {
    STAGE.each(|picture: &Picture<D3d12>| {
        if let Ok(frames) = picture.pipeline.frames.lock() {
            for frame in &frames.frames {
                unsafe {
                    wait(&frame.fence, frame.used);
                }
            }
        }
    });
    STAGE.reset();
}

pub unsafe fn draw(render: &mut Render<D3d12>, base: &IDXGISwapChain) -> Result<bool, u32> {
    let device: ID3D12Device = base.GetDevice().map_err(code)?;
    if device.GetDeviceRemovedReason().is_err() {
        return Err(DXGI_ERROR_DEVICE_REMOVED.0 as u32);
    }
    let swapchain: IDXGISwapChain3 = base.cast().map_err(code)?;
    let target: ID3D12Resource = swapchain
        .GetBuffer(swapchain.GetCurrentBackBufferIndex())
        .map_err(code)?;
    let description = target.GetDesc();
    if description.Flags.0 & D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET.0 == 0 {
        return Err(0xE000_0015);
    }
    let Some(queue) = crate::d3d12_hook::draw_queue(base, &device) else {
        return Ok(false);
    };
    let key = (device.as_raw() as u64, description.Format.0 as u32);
    let request = || Target {
        device: device.clone(),
        format: description.Format,
    };
    let Some(picture) = render.picture(&STAGE, key, request) else {
        return Ok(false);
    };
    let pipeline = &picture.pipeline;
    let mut frames = pipeline.frames.lock().map_err(|_| 0xE000_0012u32)?;
    let next = frames.uses as usize % FRAMES;
    let using = frames.uses + 1;
    let frame = &mut frames.frames[next];
    if frame.busy() {
        return Ok(false);
    }
    let view = pipeline.views.GetCPUDescriptorHandleForHeapStart();
    let plain = view_format(description.Format).map(|format| D3D12_RENDER_TARGET_VIEW_DESC {
        Format: format,
        ViewDimension: D3D12_RTV_DIMENSION_TEXTURE2D,
        ..Default::default()
    });
    device.CreateRenderTargetView(&target, plain.as_ref().map(std::ptr::from_ref), view);
    frame.allocator.Reset().map_err(code)?;
    let list = &frame.list;
    list.Reset(&frame.allocator, &pipeline.state)
        .map_err(code)?;
    let barrier = |before, after| D3D12_RESOURCE_BARRIER {
        Type: D3D12_RESOURCE_BARRIER_TYPE_TRANSITION,
        Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
        Anonymous: D3D12_RESOURCE_BARRIER_0 {
            Transition: ManuallyDrop::new(D3D12_RESOURCE_TRANSITION_BARRIER {
                // Borrowed: the barrier does not release it.
                pResource: std::mem::transmute_copy(&target),
                Subresource: D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES,
                StateBefore: before,
                StateAfter: after,
            }),
        },
    };
    let (shown, drawn) = (
        D3D12_RESOURCE_STATE_PRESENT,
        D3D12_RESOURCE_STATE_RENDER_TARGET,
    );
    list.ResourceBarrier(&[barrier(shown, drawn)]);
    list.OMSetRenderTargets(1, Some(&view), false, None);
    list.SetGraphicsRootSignature(&pipeline.root);
    list.IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLESTRIP);
    list.RSSetScissorRects(&[RECT {
        left: 0,
        top: 0,
        right: description.Width as i32,
        bottom: description.Height as i32,
    }]);
    for image in picture.images.iter().flatten() {
        list.RSSetViewports(&[D3D12_VIEWPORT {
            TopLeftX: image.x as f32,
            TopLeftY: image.y as f32,
            Width: image.width as f32,
            Height: image.height as f32,
            MinDepth: 0.0,
            MaxDepth: 1.0,
        }]);
        list.SetGraphicsRoot32BitConstant(0, pipeline.white.to_bits(), 0);
        list.SetGraphicsRoot32BitConstant(0, image.width, 1);
        list.SetGraphicsRoot32BitConstant(0, image.height, 2);
        list.SetGraphicsRootShaderResourceView(1, image.image.GetGPUVirtualAddress());
        list.DrawInstanced(4, 1, 0, 0);
    }
    list.ResourceBarrier(&[barrier(drawn, shown)]);
    list.Close().map_err(code)?;
    let commands = list.cast::<ID3D12CommandList>().map_err(code)?;
    queue.ExecuteCommandLists(&[Some(commands)]);
    // Before the signal: if that fails, the frame stays busy instead of being reused too early.
    frame.used = using;
    queue.Signal(&frame.fence, using).map_err(code)?;
    frames.uses = using;
    drop(frames);
    picture.last_use = using;
    Ok(true)
}
