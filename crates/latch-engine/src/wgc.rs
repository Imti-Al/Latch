//! Windows.Graphics.Capture frame source (fallback when the game hook is unavailable).

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::sync_channel;
use std::time::Duration;

use windows::Foundation::Metadata::ApiInformation;
use windows::Foundation::{TimeSpan, TypedEventHandler};
use windows::Graphics::Capture::{
    Direct3D11CaptureFramePool, GraphicsCaptureItem, GraphicsCaptureSession,
};
use windows::Graphics::DirectX::Direct3D11::IDirect3DDevice;
use windows::Graphics::DirectX::DirectXPixelFormat;
use windows::Graphics::SizeInt32;
use windows::Win32::Foundation::HWND;
use windows::Win32::Graphics::Direct3D11::{D3D11_TEXTURE2D_DESC, ID3D11Device, ID3D11Texture2D};
use windows::Win32::Graphics::Dxgi::IDXGIDevice;
use windows::Win32::Graphics::Gdi::HMONITOR;
use windows::Win32::System::WinRT::Direct3D11::{
    CreateDirect3D11DeviceFromDXGIDevice, IDirect3DDxgiInterfaceAccess,
};
use windows::Win32::System::WinRT::Graphics::Capture::IGraphicsCaptureItemInterop;
use windows::core::{HSTRING, IInspectable, Interface, factory};

use crate::gpu::D3d11;
use crate::targets::Source;

pub struct WgcSource {
    session: GraphicsCaptureSession,
    pool: Direct3D11CaptureFramePool,
    token: Option<i64>,
    size: SizeInt32,
    hdr: Arc<AtomicBool>,
    pub width: u32,
    pub height: u32,
    pub min_update_interval: bool,
}

fn item_for_window(window: HWND) -> Result<GraphicsCaptureItem, String> {
    let interop = factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()
        .map_err(|error| error.to_string())?;
    unsafe { interop.CreateForWindow(window) }.map_err(|error| error.to_string())
}

fn item_for_monitor(monitor: HMONITOR) -> Result<GraphicsCaptureItem, String> {
    let interop = factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()
        .map_err(|error| error.to_string())?;
    unsafe { interop.CreateForMonitor(monitor) }.map_err(|error| error.to_string())
}

fn item_for(source: Source) -> Result<GraphicsCaptureItem, String> {
    match source {
        Source::Window(window) => item_for_window(HWND(window as *mut _)),
        Source::Monitor(monitor) => item_for_monitor(HMONITOR(monitor as *mut _)),
    }
}

fn winrt_device(device: &ID3D11Device) -> windows::core::Result<IDirect3DDevice> {
    unsafe { CreateDirect3D11DeviceFromDXGIDevice(&device.cast::<IDXGIDevice>()?) }?.cast()
}

/// On an HDR display Windows composes in linear FP16; 8 bits would clip everything above 80 nits.
fn pixel_format(hdr: bool) -> DirectXPixelFormat {
    if hdr {
        DirectXPixelFormat::R16G16B16A16Float
    } else {
        DirectXPixelFormat::B8G8R8A8UIntNormalized
    }
}

/// Runs `work` on a single frame, on a device of its own.
pub fn first_frame<T: Send + 'static>(
    source: Source,
    hdr: bool,
    work: impl FnOnce(&D3d11, &ID3D11Texture2D) -> Result<T, String> + Send + 'static,
) -> Result<T, String> {
    crate::session::with_winrt(|| {
        let d3d = D3d11::new_nvidia()?;
        let mut wgc = WgcSource::open(&d3d, source, hdr)?;
        let (sender, receiver) = sync_channel(1);
        let mut work = Some(work);
        // Only the callback uses the context.
        wgc.start(move |texture, _, _, _| {
            if let Some(work) = work.take() {
                let _ = sender.try_send(work(&d3d, texture));
            }
        })?;
        receiver
            .recv_timeout(Duration::from_secs(2))
            .map_err(|_| "Windows delivered no picture".to_owned())?
    })
}

impl WgcSource {
    /// Opens a capture of `source` (the session's target, never "whatever is foreground now").
    pub fn open(d3d: &D3d11, source: Source, hdr: bool) -> Result<Self, String> {
        let item = item_for(source)?;
        let direct3d = winrt_device(&d3d.device).map_err(|error| error.to_string())?;
        let size = item.Size().map_err(|error| error.to_string())?;
        if size.Width <= 0 || size.Height <= 0 {
            return Err(format!(
                "WGC returned unsupported dimensions {}x{}",
                size.Width, size.Height
            ));
        }
        let pool =
            Direct3D11CaptureFramePool::CreateFreeThreaded(&direct3d, pixel_format(hdr), 2, size)
                .map_err(|error| error.to_string())?;
        let session = pool
            .CreateCaptureSession(&item)
            .map_err(|error| error.to_string())?;
        let min_update_interval = set_update_interval(&session);
        // The yellow outline is Windows' capture indicator. This is the documented opt-out; the OS
        // may refuse it (older builds, no borderless access), and then the outline stays.
        match session.SetIsBorderRequired(false) {
            Ok(()) => eprintln!("capture outline: opted out"),
            Err(error) => eprintln!("capture outline stays (Windows refused the opt-out: {error})"),
        }
        Ok(Self {
            session,
            pool,
            token: None,
            size,
            hdr: Arc::new(AtomicBool::new(hdr)),
            width: size.Width as u32,
            height: size.Height as u32,
            min_update_interval,
        })
    }

    /// Follows HDR being switched on or off during a capture, with the next frame.
    pub fn set_hdr(&self, hdr: bool) {
        self.hdr.store(hdr, Ordering::Release);
    }

    /// `on_frame(texture, width, height, qpc_100ns)` runs on a WGC callback thread.
    pub fn start(
        &mut self,
        on_frame: impl FnMut(&ID3D11Texture2D, u32, u32, i64) + Send + 'static,
    ) -> Result<(), String> {
        let hdr = self.hdr.clone();
        // WinRT handlers are Fn; FrameArrived callbacks are serialized anyway. With the pool's size and format.
        let state = std::sync::Mutex::new((on_frame, self.size, hdr.load(Ordering::Acquire)));
        let handler =
            TypedEventHandler::<Direct3D11CaptureFramePool, IInspectable>::new(move |pool, _| {
                let Some(pool) = pool.as_ref() else {
                    return Ok(());
                };
                let frame = pool.TryGetNextFrame()?;
                let timestamp = frame.SystemRelativeTime()?.Duration;
                let texture = frame.Surface()?.cast::<IDirect3DDxgiInterfaceAccess>()?;
                let texture = unsafe { texture.GetInterface::<ID3D11Texture2D>() }?;
                crate::stats::mark("1_wgc_arrived", timestamp);
                let mut description = D3D11_TEXTURE2D_DESC::default();
                unsafe { texture.GetDesc(&mut description) };
                let content = frame.ContentSize()?;
                let Ok(mut state) = state.lock() else {
                    return Ok(());
                };
                let (on_frame, size, pool_hdr) = &mut *state;
                let began = std::time::Instant::now();
                on_frame(&texture, description.Width, description.Height, timestamp);
                crate::stats::mark("callback_cost", began.elapsed().as_nanos() as i64 / 100);
                frame.Close()?;
                // Here, not in `set_hdr`: never while another thread takes a frame from the pool. The size
                // follows a resized window with the next frame; a minimised one may report nothing.
                let hdr = hdr.load(Ordering::Acquire);
                let resized = content != *size && content.Width > 0 && content.Height > 0;
                if resized || *pool_hdr != hdr {
                    *pool_hdr = hdr;
                    if resized {
                        *size = content;
                    }
                    if let Err(error) = unsafe { texture.GetDevice() }
                        .and_then(|device| winrt_device(&device))
                        .and_then(|device| pool.Recreate(&device, pixel_format(hdr), 2, *size))
                    {
                        eprintln!("WGC did not follow a change of size or HDR: {error}");
                    }
                }
                Ok(())
            });
        self.token = Some(
            self.pool
                .FrameArrived(&handler)
                .map_err(|error| error.to_string())?,
        );
        self.session
            .StartCapture()
            .map_err(|error| error.to_string())
    }
}

impl Drop for WgcSource {
    fn drop(&mut self) {
        let _ = self.session.Close();
        if let Some(token) = self.token {
            let _ = self.pool.RemoveFrameArrived(token);
        }
        let _ = self.pool.Close();
    }
}

/// Runtime detection; without MinUpdateInterval the session's rational QPC pacer throttles.
fn set_update_interval(session: &GraphicsCaptureSession) -> bool {
    let present = ApiInformation::IsPropertyPresent(
        &HSTRING::from("Windows.Graphics.Capture.GraphicsCaptureSession"),
        &HSTRING::from("MinUpdateInterval"),
    )
    .unwrap_or(false);
    if !present {
        return false;
    }
    match session.SetMinUpdateInterval(TimeSpan {
        // Diagnostic override in microseconds (0 = leave WGC at its default).
        Duration: match std::env::var("LATCH_WGC_MIN_US")
            .ok()
            .and_then(|us| us.parse::<i64>().ok())
        {
            Some(0) => return false,
            Some(us) => us * 10,
            // 1 ms = every composed frame; FramePacer does the output-rate selection. Asking WGC
            // for the output interval itself quantized delivery below it (33-59 fps for 60).
            None => 10_000,
        },
    }) {
        Ok(()) => true,
        Err(error) => {
            eprintln!("WGC MinUpdateInterval was rejected; using application pacing: {error}");
            false
        }
    }
}

pub fn scaled_output_dimensions(input_width: u32, input_height: u32) -> (u32, u32) {
    const MAX_WIDTH: u32 = 3840;
    const MAX_HEIGHT: u32 = 2160;
    let scale = (MAX_WIDTH as f64 / input_width as f64)
        .min(MAX_HEIGHT as f64 / input_height as f64)
        .min(1.0);
    let width = ((input_width as f64 * scale) as u32 & !1).max(2);
    let height = ((input_height as f64 * scale) as u32 & !1).max(2);
    (width, height)
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::Graphics::Dxgi::Common::{
        DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_R16G16B16A16_FLOAT,
    };

    #[test]
    #[ignore = "needs a primary display that shows changes"]
    fn a_running_capture_follows_hdr() {
        crate::session::with_winrt(|| {
            let d3d = D3d11::new_nvidia()?;
            let source = crate::targets::display_of(0);
            let mut wgc = WgcSource::open(&d3d, source, false)?;
            let (sender, receiver) = std::sync::mpsc::channel();
            wgc.start(move |texture, _, _, _| {
                let mut description = D3D11_TEXTURE2D_DESC::default();
                unsafe { texture.GetDesc(&mut description) };
                let _ = sender.send(description.Format);
            })?;
            let wait_for = |format| {
                let end = std::time::Instant::now() + Duration::from_secs(5);
                while receiver.recv_timeout(Duration::from_secs(5)) != Ok(format) {
                    assert!(std::time::Instant::now() < end, "no frame in {format:?}");
                }
            };
            wait_for(DXGI_FORMAT_B8G8R8A8_UNORM);
            wgc.set_hdr(true);
            wait_for(DXGI_FORMAT_R16G16B16A16_FLOAT);
            wgc.set_hdr(false);
            wait_for(DXGI_FORMAT_B8G8R8A8_UNORM);
            Ok(())
        })
        .unwrap();
    }

    #[test]
    fn output_dimensions_are_even_and_aspect_preserved() {
        assert_eq!(scaled_output_dimensions(3840, 2115), (3840, 2114));
        let (width, height) = scaled_output_dimensions(7680, 4320);
        assert_eq!((width, height), (3840, 2160));
        assert_eq!(scaled_output_dimensions(100, 100), (100, 100));
    }
}
