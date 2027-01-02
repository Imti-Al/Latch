#[cfg(not(target_arch = "x86_64"))]
compile_error!("the initial Latch capture hook supports x64 only");

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u32)]
pub enum SlotState {
    Free = 0,
    Writing = 1,
    Ready = 2,
    Reading = 3,
    Faulted = 4,
}

#[derive(Debug, Clone, Copy, Default)]
#[repr(C)]
pub struct SharedSlotDescriptor {
    pub generation: u64,
    pub sequence: u64,
    pub timestamp_100ns: i64,
    pub width: u32,
    pub height: u32,
    pub dxgi_format: u32,
    pub state: u32,
    pub source_handle: u64,
}

impl SharedSlotDescriptor {
    pub fn state_atomic(&self) -> &std::sync::atomic::AtomicU32 {
        unsafe { &*(&self.state as *const u32 as *const std::sync::atomic::AtomicU32) }
    }

    pub fn set_state(&self, state: SlotState) {
        self.state_atomic()
            .store(state as u32, std::sync::atomic::Ordering::Release);
    }

    /// Compare-and-swap; the consumer's Reading→Free fails if the producer rebuilt the slot meanwhile.
    pub fn transition(&self, from: SlotState, to: SlotState) -> bool {
        self.state_atomic()
            .compare_exchange(
                from as u32,
                to as u32,
                std::sync::atomic::Ordering::AcqRel,
                std::sync::atomic::Ordering::Acquire,
            )
            .is_ok()
    }

    /// Written last by the producer (Release) after the handle and dimensions; 0 = not published.
    pub fn generation_atomic(&self) -> &std::sync::atomic::AtomicU64 {
        unsafe { &*(&self.generation as *const u64 as *const std::sync::atomic::AtomicU64) }
    }

    pub fn current_state(&self) -> SlotState {
        match self
            .state_atomic()
            .load(std::sync::atomic::Ordering::Acquire)
        {
            0 => SlotState::Free,
            1 => SlotState::Writing,
            2 => SlotState::Ready,
            3 => SlotState::Reading,
            _ => SlotState::Faulted,
        }
    }
}

mod d3d11_hook;
mod d3d12_hook;
mod dlss;
mod frames;
mod gl_hook;
pub mod monitor;
mod producer;
pub use d3d11_hook::*;
pub use dlss::dlss_poll;
pub use frames::*;
pub use monitor::{
    MONITOR_PICTURES, MONITOR_PIXEL_BYTES, MONITOR_VERSION, MonitorHeader, MonitorPicture,
    monitor_event_name, monitor_name,
};
pub use producer::*;

#[cfg(windows)]
mod d3d11 {
    use windows::Win32::Foundation::{CloseHandle, HANDLE};
    use windows::Win32::Graphics::Direct3D11::{
        D3D11_BIND_SHADER_RESOURCE, D3D11_RESOURCE_MISC_SHARED_KEYEDMUTEX,
        D3D11_RESOURCE_MISC_SHARED_NTHANDLE, D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT,
        ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D,
    };
    use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT, DXGI_SAMPLE_DESC};
    use windows::Win32::Graphics::Dxgi::{
        DXGI_SHARED_RESOURCE_READ, DXGI_SHARED_RESOURCE_WRITE, IDXGIKeyedMutex, IDXGIResource1,
    };
    use windows::core::{Interface, PCWSTR};

    pub struct ProducerSharedTexture {
        pub texture: ID3D11Texture2D,
        pub handle: HANDLE,
        pub mutex: IDXGIKeyedMutex,
    }

    impl Drop for ProducerSharedTexture {
        fn drop(&mut self) {
            if let Err(error) = unsafe { CloseHandle(self.handle) } {
                eprintln!("shared texture handle close failed: {error}");
            }
        }
    }

    pub fn create_shared_texture(
        device: &ID3D11Device,
        width: u32,
        height: u32,
        format: DXGI_FORMAT,
    ) -> windows::core::Result<ProducerSharedTexture> {
        create_shared_texture_stepped(device, width, height, format).map_err(|(_, error)| error)
    }

    /// Like `create_shared_texture`, but also reports which step failed:
    /// 1 CreateTexture2D, 2 IDXGIResource1 cast, 3 CreateSharedHandle, 4 keyed-mutex cast.
    pub fn create_shared_texture_stepped(
        device: &ID3D11Device,
        width: u32,
        height: u32,
        format: DXGI_FORMAT,
    ) -> Result<ProducerSharedTexture, (u32, windows::core::Error)> {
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
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
            CPUAccessFlags: 0,
            MiscFlags: (D3D11_RESOURCE_MISC_SHARED_NTHANDLE.0
                | D3D11_RESOURCE_MISC_SHARED_KEYEDMUTEX.0) as u32,
        };
        let mut texture = None;
        unsafe { device.CreateTexture2D(&description, None, Some(&mut texture)) }
            .map_err(|error| (1, error))?;
        let texture = texture.ok_or((
            1,
            windows::core::Error::from_hresult(windows::Win32::Foundation::E_FAIL),
        ))?;
        let resource = texture
            .cast::<IDXGIResource1>()
            .map_err(|error| (2, error))?;
        let handle = unsafe {
            resource.CreateSharedHandle(
                None,
                (DXGI_SHARED_RESOURCE_READ | DXGI_SHARED_RESOURCE_WRITE).0,
                PCWSTR::null(),
            )
        }
        .map_err(|error| (3, error))?;
        let mutex = match texture.cast::<IDXGIKeyedMutex>() {
            Ok(mutex) => mutex,
            Err(error) => {
                let _ = unsafe { CloseHandle(handle) };
                return Err((4, error));
            }
        };
        Ok(ProducerSharedTexture {
            texture,
            handle,
            mutex,
        })
    }

    /// Returns the raw AcquireSync code; only 0 (WAIT_OBJECT_0) means ownership.
    /// The windows-rs wrapper maps WAIT_TIMEOUT/WAIT_ABANDONED (positive HRESULTs) to Ok,
    /// so the vtable is called directly.
    pub fn acquire(mutex: &IDXGIKeyedMutex, key: u64, timeout_ms: u32) -> u32 {
        unsafe { (Interface::vtable(mutex).AcquireSync)(Interface::as_raw(mutex), key, timeout_ms) }
            .0 as u32
    }

    pub fn release(mutex: &IDXGIKeyedMutex, key: u64) -> u32 {
        match unsafe { mutex.ReleaseSync(key) } {
            Ok(()) => 0,
            Err(error) => error.code().0 as u32,
        }
    }

    pub fn release_and_flush(
        mutex: &IDXGIKeyedMutex,
        context: &ID3D11DeviceContext,
        key: u64,
    ) -> u32 {
        let result = release(mutex, key);
        if result == 0 {
            unsafe { context.Flush() };
        }
        result
    }
}

#[cfg(windows)]
pub use d3d11::*;
