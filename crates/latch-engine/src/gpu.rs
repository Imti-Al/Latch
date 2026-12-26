use windows::Win32::Foundation::{
    CloseHandle, DUPLICATE_SAME_ACCESS, DuplicateHandle, HANDLE, HMODULE,
};
use windows::Win32::Graphics::Direct3D::{D3D_DRIVER_TYPE_UNKNOWN, D3D_FEATURE_LEVEL_11_0};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_SDK_VERSION, D3D11CreateDevice, ID3D11Device,
    ID3D11Device1, ID3D11DeviceContext, ID3D11Texture2D,
};
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory1, DXGI_ERROR_NOT_FOUND, IDXGIAdapter1, IDXGIFactory1, IDXGIKeyedMutex,
};
use windows::Win32::System::Threading::GetCurrentProcess;
use windows::core::Interface;

pub struct ConsumerSharedTexture {
    pub texture: ID3D11Texture2D,
    pub mutex: IDXGIKeyedMutex,
}

pub fn open_shared_texture(
    device: &ID3D11Device,
    source_process: HANDLE,
    source_handle: HANDLE,
) -> Result<ConsumerSharedTexture, String> {
    let device1 = device
        .cast::<ID3D11Device1>()
        .map_err(|error| error.to_string())?;
    let mut local = HANDLE::default();
    unsafe {
        DuplicateHandle(
            source_process,
            source_handle,
            GetCurrentProcess(),
            &mut local,
            0,
            false,
            DUPLICATE_SAME_ACCESS,
        )
    }
    .map_err(|error| error.to_string())?;
    let opened = unsafe { device1.OpenSharedResource1::<ID3D11Texture2D>(local) };
    let close = unsafe { CloseHandle(local) };
    let texture = opened.map_err(|error| error.to_string())?;
    close.map_err(|error| error.to_string())?;
    let mutex = texture
        .cast::<IDXGIKeyedMutex>()
        .map_err(|error| error.to_string())?;
    Ok(ConsumerSharedTexture { texture, mutex })
}

#[derive(Clone)]
pub struct D3d11 {
    pub adapter: IDXGIAdapter1,
    pub device: ID3D11Device,
    pub context: ID3D11DeviceContext,
    pub name: String,
    pub luid: String,
}

impl D3d11 {
    pub fn new_nvidia() -> Result<Self, String> {
        let factory: IDXGIFactory1 =
            unsafe { CreateDXGIFactory1() }.map_err(|error| error.to_string())?;
        for index in 0.. {
            let adapter = match unsafe { factory.EnumAdapters1(index) } {
                Ok(adapter) => adapter,
                Err(error) if error.code() == DXGI_ERROR_NOT_FOUND => break,
                Err(error) => return Err(error.to_string()),
            };
            let description = unsafe { adapter.GetDesc1() }.map_err(|error| error.to_string())?;
            if description.VendorId != 0x10de {
                continue;
            }
            let levels = [D3D_FEATURE_LEVEL_11_0];
            let mut device = None;
            let mut context = None;
            unsafe {
                D3D11CreateDevice(
                    &adapter,
                    D3D_DRIVER_TYPE_UNKNOWN,
                    HMODULE::default(),
                    D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                    Some(&levels),
                    D3D11_SDK_VERSION,
                    Some(&mut device),
                    None,
                    Some(&mut context),
                )
            }
            .map_err(|error| format!("D3D11CreateDevice on NVIDIA adapter failed: {error}"))?;
            return Ok(Self {
                name: String::from_utf16_lossy(&description.Description)
                    .trim_end_matches('\0')
                    .to_owned(),
                luid: format!(
                    "{:08x}-{:08x}",
                    description.AdapterLuid.HighPart, description.AdapterLuid.LowPart
                ),
                adapter,
                device: device.ok_or_else(|| "D3D11CreateDevice returned no device".to_owned())?,
                context: context
                    .ok_or_else(|| "D3D11CreateDevice returned no context".to_owned())?,
            });
        }
        Err("no NVIDIA D3D11 adapter found".into())
    }

    pub fn device_ptr(&self) -> *mut core::ffi::c_void {
        self.device.as_raw()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM;

    #[test]
    fn shared_texture_opens_and_cycles_keyed_mutex_ownership() {
        let producer = D3d11::new_nvidia().unwrap();
        let consumer = D3d11::new_nvidia().unwrap();
        assert_eq!(producer.luid, consumer.luid);
        let shared =
            latch_hook::create_shared_texture(&producer.device, 64, 64, DXGI_FORMAT_B8G8R8A8_UNORM)
                .unwrap();
        assert_eq!(latch_hook::acquire(&shared.mutex, 0, 0), 0);
        assert_eq!(
            latch_hook::release_and_flush(&shared.mutex, &producer.context, 1),
            0
        );
        // Wrong key: must report WAIT_TIMEOUT, never ownership.
        assert_eq!(
            latch_hook::acquire(&shared.mutex, 0, 0),
            latch_hook::WAIT_TIMEOUT_CODE
        );
        let opened = open_shared_texture(
            &consumer.device,
            unsafe { GetCurrentProcess() },
            shared.handle,
        )
        .unwrap();
        assert_eq!(latch_hook::acquire(&opened.mutex, 1, 0), 0);
        assert_eq!(
            latch_hook::release_and_flush(&opened.mutex, &consumer.context, 0),
            0
        );
        assert_eq!(latch_hook::acquire(&shared.mutex, 0, 0), 0);
        assert_eq!(
            latch_hook::release_and_flush(&shared.mutex, &producer.context, 1),
            0
        );
    }
}
