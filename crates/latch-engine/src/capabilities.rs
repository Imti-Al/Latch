use serde::Serialize;
use windows::Foundation::Metadata::ApiInformation;
use windows::Win32::Foundation::HMODULE;
use windows::Win32::Graphics::Direct3D::{D3D_DRIVER_TYPE_UNKNOWN, D3D_FEATURE_LEVEL_11_0};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_SDK_VERSION, D3D11CreateDevice, ID3D11Device1,
};
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory1, DXGI_ERROR_NOT_FOUND, IDXGIAdapter1, IDXGIFactory1,
};
use windows::core::{HSTRING, Interface};

#[derive(Debug, Serialize)]
pub struct CapabilityReport {
    pub nvidia_adapters: Vec<AdapterProbe>,
    pub nvenc: NvencProbe,
    pub wgc_min_update_interval: Result<bool, String>,
}

#[derive(Debug, Serialize)]
pub struct AdapterProbe {
    pub name: String,
    pub dedicated_video_memory: u64,
    pub luid: String,
    pub d3d11_device: Result<(), String>,
}

#[derive(Debug, Serialize)]
pub struct NvencProbe {
    pub library: &'static str,
    pub create_instance_available: bool,
    pub error: Option<String>,
}

pub fn probe() -> CapabilityReport {
    CapabilityReport {
        nvidia_adapters: nvidia_adapters(),
        nvenc: nvenc_probe(),
        wgc_min_update_interval: wgc_min_update_interval(),
    }
}

fn nvidia_adapters() -> Vec<AdapterProbe> {
    let mut adapters = Vec::new();
    let factory: IDXGIFactory1 = match unsafe { CreateDXGIFactory1() } {
        Ok(factory) => factory,
        Err(error) => {
            adapters.push(AdapterProbe {
                name: format!("DXGI factory creation failed: {error}"),
                dedicated_video_memory: 0,
                luid: String::new(),
                d3d11_device: Err("not attempted".into()),
            });
            return adapters;
        }
    };
    for index in 0.. {
        let adapter: IDXGIAdapter1 = match unsafe { factory.EnumAdapters1(index) } {
            Ok(adapter) => adapter,
            Err(error) if error.code() == DXGI_ERROR_NOT_FOUND => break,
            Err(error) => {
                adapters.push(AdapterProbe {
                    name: format!("adapter enumeration failed: {error}"),
                    dedicated_video_memory: 0,
                    luid: String::new(),
                    d3d11_device: Err("not attempted".into()),
                });
                break;
            }
        };
        let Ok(description) = (unsafe { adapter.GetDesc1() }) else {
            continue;
        };
        if description.VendorId != 0x10de {
            continue;
        }
        let name = String::from_utf16_lossy(&description.Description)
            .trim_end_matches('\0')
            .to_owned();
        let luid = format!(
            "{:08x}-{:08x}",
            description.AdapterLuid.HighPart, description.AdapterLuid.LowPart
        );
        let d3d11_device = probe_d3d11(&adapter).map_err(|error| error.to_string());
        adapters.push(AdapterProbe {
            name,
            dedicated_video_memory: description.DedicatedVideoMemory as u64,
            luid,
            d3d11_device,
        });
    }
    adapters
}

fn probe_d3d11(adapter: &IDXGIAdapter1) -> windows::core::Result<()> {
    let levels = [D3D_FEATURE_LEVEL_11_0];
    let mut device = None;
    unsafe {
        D3D11CreateDevice(
            adapter,
            D3D_DRIVER_TYPE_UNKNOWN,
            HMODULE::default(),
            D3D11_CREATE_DEVICE_BGRA_SUPPORT,
            Some(&levels),
            D3D11_SDK_VERSION,
            Some(&mut device),
            None,
            None,
        )?;
    }
    let _device1: ID3D11Device1 = device
        .expect("successful device creation returned no device")
        .cast()?;
    Ok(())
}

fn nvenc_probe() -> NvencProbe {
    const LIBRARY_NAME: &str = "nvEncodeAPI64.dll";
    match unsafe { libloading::Library::new(LIBRARY_NAME) } {
        Ok(library) => match unsafe {
            library.get::<unsafe extern "C" fn(*mut core::ffi::c_void) -> i32>(
                b"NvEncodeAPICreateInstance\0",
            )
        } {
            Ok(_) => NvencProbe {
                library: LIBRARY_NAME,
                create_instance_available: true,
                error: None,
            },
            Err(error) => NvencProbe {
                library: LIBRARY_NAME,
                create_instance_available: false,
                error: Some(error.to_string()),
            },
        },
        Err(error) => NvencProbe {
            library: LIBRARY_NAME,
            create_instance_available: false,
            error: Some(error.to_string()),
        },
    }
}

fn wgc_min_update_interval() -> Result<bool, String> {
    ApiInformation::IsPropertyPresent(
        &HSTRING::from("Windows.Graphics.Capture.GraphicsCaptureSession"),
        &HSTRING::from("MinUpdateInterval"),
    )
    .map_err(|error| error.to_string())
}
